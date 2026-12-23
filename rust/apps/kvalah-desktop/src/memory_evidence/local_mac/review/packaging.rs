//! Review a bounded package build that stopped before it produced a valid receipt.

use super::{
    Anchors, Directory, checkout, collect, json, prepared, read_member, require, rows,
    step_duration_us, validate_identity,
};
use serde::Deserialize;
use std::{ffi::OsString, io, path::Path};

const MEMBERS: &[&str] = &[
    "inspect.log",
    "prepare.stdout",
    "package.stdout",
    "controller.json",
    "build.log",
    "toolchain.log",
    "resources.log",
    "recovery.stdout",
];
const CPU_LIMIT_PERCENT: u64 = 25;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    run_id: String,
    attempt: String,
    observation: Anchors,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Controller {
    phase: String,
    elapsed_ms: u64,
    exit: u32,
    ssh_completed: bool,
    result_sha256: String,
}

fn decimal(raw: &str, places: u32) -> Option<u64> {
    let (whole, fraction) = raw
        .split_once('.')
        .map_or((raw, None), |(whole, tail)| (whole, Some(tail)));
    if !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let fraction = match fraction {
        Some(tail)
            if !tail.is_empty()
                && tail.len() <= places as usize
                && tail.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            tail.parse::<u64>()
                .ok()?
                .checked_mul(10_u64.pow(places - tail.len() as u32))?
        }
        None => 0,
        _ => return None,
    };
    whole
        .parse::<u64>()
        .ok()?
        .checked_mul(10_u64.pow(places))?
        .checked_add(fraction)
}

struct Sampling {
    count: usize,
    cpu_max_milli_percent: u64,
    violations: Vec<&'static str>,
}

fn resources(raw: &[u8], start: u64, finish: u64) -> io::Result<Sampling> {
    let text = std::str::from_utf8(raw).map_err(io::Error::other)?;
    let mut count = 0;
    let mut cpu_max_milli_percent = 0;
    let mut violations = Vec::new();
    let mut previous = None;
    let mut logical_cores = None;
    for line in text.lines() {
        require(
            violations.is_empty(),
            "Mac watchdog recorded a sample after its stop condition",
        )?;
        let fields = line.split_ascii_whitespace().collect::<Vec<_>>();
        let [clock, cpu, cores, ac, pressure, thermal, sampled] = fields.as_slice() else {
            return Err(io::Error::other("incomplete Mac package resource sample"));
        };
        let micros =
            decimal(clock, 6).ok_or_else(|| io::Error::other("invalid Mac resource timestamp"))?;
        let percent_tenths =
            decimal(cpu, 1).ok_or_else(|| io::Error::other("invalid observed CPU percent"))?;
        let cores = cores.parse::<u64>().map_err(io::Error::other)?;
        require(
            (8..=512).contains(&cores)
                && logical_cores.is_none_or(|last| last == cores)
                && percent_tenths <= cores * 1000
                && (start..=finish).contains(&micros)
                && previous.is_none_or(|last| last < micros)
                && [ac, thermal, sampled]
                    .into_iter()
                    .all(|value| matches!(*value, "0" | "1"))
                && pressure.parse::<u32>().is_ok(),
            "inconsistent Mac package resource sample",
        )?;
        for (failed, cause) in [
            (*sampled != "1", "process_sampling_failed"),
            (*ac != "1", "ac_power_lost"),
            (*pressure != "1", "memory_pressure"),
            (*thermal != "1", "thermal_warning"),
            (
                percent_tenths > CPU_LIMIT_PERCENT * 10 * cores,
                "cpu_limit_exceeded",
            ),
        ] {
            if failed {
                violations.push(cause);
            }
        }
        cpu_max_milli_percent = cpu_max_milli_percent.max(percent_tenths * 100 / cores);
        logical_cores = Some(cores);
        previous = Some(micros);
        count += 1;
    }
    require(count > 0, "Mac package resource samples are missing")?;
    Ok(Sampling {
        count,
        cpu_max_milli_percent,
        violations,
    })
}

fn review(scope: &Scope, dir: &Directory) -> io::Result<serde_json::Value> {
    require(
        scope
            .run_id
            .strip_prefix("mac-ci-")
            .and_then(|rest| rest.split_once('-'))
            .is_some_and(|(revision, stamp)| {
                revision.len() == 7
                    && scope.observation.subject.commit.starts_with(revision)
                    && stamp.len() == 16
                    && stamp.as_bytes()[8] == b'T'
                    && stamp.ends_with('Z')
                    && stamp[..8]
                        .bytes()
                        .chain(stamp[9..15].bytes())
                        .all(|byte| byte.is_ascii_digit())
            })
            && scope
                .attempt
                .strip_prefix("package-build-")
                .is_some_and(|suffix| {
                    !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
                }),
        "invalid Mac package attempt scope",
    )?;
    let anchors = &scope.observation;
    let evidence = collect(dir, anchors, MEMBERS, 128 * 1024)?;
    let before = rows(&evidence["inspect.log"])?;
    validate_identity(anchors, &before)?;
    let prepare = rows(&evidence["prepare.stdout"])?;
    let terminal = rows(&evidence["package.stdout"])?;
    let recovery = rows(&evidence["recovery.stdout"])?;
    let controller: Controller = serde_json::from_slice(&evidence["controller.json"])?;
    let duration = step_duration_us(&terminal)?;
    let start = terminal["monotonic_start_us"]
        .parse::<u64>()
        .map_err(io::Error::other)?;
    require(
        prepared(&anchors.subject, &prepare)
            && checkout(&anchors.subject, &recovery)
            && controller.phase == scope.attempt
            && controller.ssh_completed
            && controller.exit == 23
            && controller.elapsed_ms >= duration / 1000
            && controller.result_sha256 == anchors.files["package.stdout"]
            && terminal.get("native_test_exit") == Some(&"124")
            && terminal.get("native_log_sha256") == Some(&anchors.files["build.log"].as_str())
            && terminal.get("toolchain_log_sha256")
                == Some(&anchors.files["toolchain.log"].as_str())
            && terminal.get("resource_log_sha256")
                == Some(&anchors.files["resources.log"].as_str())
            && recovery.get("primary_log_sha256") == Some(&anchors.files["build.log"].as_str())
            && recovery.get("original_diff_sha256") == Some(&anchors.original_diff_sha256.as_str())
            && recovery.get("build_lock_present") == Some(&"1"),
        "Mac package controller, resource or retained fence evidence differs",
    )?;
    let tools = std::str::from_utf8(&evidence["toolchain.log"]).map_err(io::Error::other)?;
    require(
        tools.lines().next() == Some("Darwin arm64"),
        "native Mac packaging toolchain is missing",
    )?;
    let measured = resources(&evidence["resources.log"], start, start + duration)?;
    let build_log = std::str::from_utf8(&evidence["build.log"]).map_err(io::Error::other)?;
    let count = |field: &str| {
        recovery
            .get(field)
            .and_then(|raw| raw.parse::<u64>().ok())
            .ok_or_else(|| io::Error::other(format!("missing Mac recovery count {field}")))
    };
    let observed_reason = if measured.violations.is_empty() {
        "guard_exit_without_sampled_violation"
    } else {
        "sampled_resource_limit"
    };
    Ok(json!({
        "contract": "kvalah-local-mac-package-stop/1",
        "origin": "local_mac",
        "subject": anchors.subject,
        "hardware": anchors.hardware,
        "run_id": scope.run_id,
        "attempt": scope.attempt,
        "duration_us": duration,
        "controller_elapsed_ms": controller.elapsed_ms,
        "cpu_limit_percent": CPU_LIMIT_PERCENT,
        "cpu_max_sample_milli_percent": measured.cpu_max_milli_percent,
        "resource_samples": measured.count,
        "outcome": observed_reason,
        "sampled_violations": measured.violations,
        "zip_started": build_log.lines().any(|line| line.contains("building") && line.contains("target=macOS zip")),
        "dmg_started": build_log.lines().any(|line| line.contains("building") && line.contains("target=DMG")),
        "scoped_processes_after_observation": count("scoped_process_count")?,
        "scoped_attachment_records_after_observation": count("scoped_attachment_records")?,
        "fence_retained": true,
        "release_observed": false,
        "primary_sha256": anchors.files,
        "local_logical_jobs_passed": 0,
        "hosted_credit": 0,
        "full_campaign_permission": false,
    }))
}

pub(crate) fn cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let [Some(artifacts), Some(anchors), None] = [args.next(), args.next(), args.next()] else {
        return Err(io::Error::other(
            "expected local package attempt primary records and external anchors",
        ));
    };
    let scope: Scope = serde_json::from_slice(&read_member(Path::new(&anchors), 16 * 1024)?)?;
    let dir = Directory::open(Path::new(&artifacts)).map_err(io::Error::other)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &review(&scope, &dir)?)?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_sampled_overage_from_an_unexplained_guard_stop() -> io::Result<()> {
        let raw = b"100.1 250 10 1 1 1 1\n102.400001 421 10 1 1 1 1\n";
        let summary = resources(raw, 100_000_000, 103_000_000)?;
        assert_eq!(summary.count, 2);
        assert_eq!(summary.cpu_max_milli_percent, 42_100);
        assert_eq!(summary.violations, ["cpu_limit_exceeded"]);
        let under = resources(b"100.001 250 10 1 1 1 1\n", 100_000_000, 101_000_000)?;
        assert!(under.violations.is_empty());
        assert!(resources(raw, 101_000_000, 103_000_000).is_err());
        assert!(
            resources(
                b"100.1 421 10 1 1 1 1\n102 0 10 1 1 1 1\n",
                100_000_000,
                103_000_000
            )
            .is_err()
        );
        assert!(
            resources(
                b"100.1 0 10 1 1 1 1\n102 0 12 1 1 1 1\n",
                100_000_000,
                103_000_000
            )
            .is_err()
        );
        Ok(())
    }
}
