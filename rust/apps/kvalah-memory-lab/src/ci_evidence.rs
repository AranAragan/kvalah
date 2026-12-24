//! Cross-check the operator's Hosted CI ledger against separately collected job data.
use crate::{
    campaign_evidence::EXPECTED_JOBS,
    ci_topology::{FUSION_SHARD_COMMAND, FUSION_SHARD_NATIVE},
    hash, hex, parse_id,
};

pub mod artifacts;
pub mod collection;
pub mod sources;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

const COMPUTE_CPU: &str = "Compute CPU integration";
const FUSION_SHARD_LEGACY: &str =
    "Run node scripts/fusion-shard-smoke.mjs fusion-shard-smoke.json small";
const WINDOWS_NATIVE: &str = "Native x86_64-pc-windows-msvc";
const RUST_JOB_DRAIN_COMMAND: &str = r#"(cd rust && cargo test --locked -p kvalah-platform --lib appcontainer::tests::job_drain_) 2>&1 | tee "$RUST01_EVIDENCE/mt01-fragment-job-drain.log""#;
const LEGACY_JOB_DRAIN_COMMAND: &str = r#"python -I -B scripts/lab/memory-transfer/test_launch_fragment.py 2>&1 | tee "$RUST01_EVIDENCE/mt01-fragment-job-drain.log""#;
const JOB_DRAIN_CASES: [&str; 3] = [
    "job_drain_waits_for_empty_membership_and_signalled_root",
    "job_drain_rejects_completion_after_the_original_deadline",
    "job_drain_rejects_foreign_members_before_polling_the_root",
];

#[derive(Deserialize)]
struct Ledger {
    commit: String,
    tree: String,
    latest: Vec<Job>,
    attempts: Vec<Job>,
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
struct Job {
    id: u64,
    run_id: u64,
    run_attempt: u64,
    event: String,
    name: String,
    head_sha: String,
    workflow: String,
    status: String,
    conclusion: Option<String>,
    steps: Vec<Step>,
    checkout_sha: Option<String>,
    checkout_tree: Option<String>,
    log_sha256: Option<String>,
    observations_before_first_step: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    runner: Option<RunnerEvidence>,
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct RunnerEvidence {
    id: Option<u64>,
    started_at: Option<String>,
    completed_at: Option<String>,
}

impl RunnerEvidence {
    fn assigned(&self) -> bool {
        self.id.is_some_and(|id| id > 0)
    }

    fn phase(&self, status: &str, steps: usize) -> &'static str {
        if self.assigned() {
            "assigned"
        } else if steps > 0 {
            "runner_unconfirmed_after_steps"
        } else {
            match status {
                "pending" => "pending",
                "queued" => "queued",
                "completed" if self.id == Some(0) => "completed_unassigned",
                _ => "runner_unconfirmed",
            }
        }
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
struct Step {
    name: String,
    status: String,
    conclusion: Option<String>,
    number: u64,
}

#[derive(Deserialize)]
struct Independent {
    repository: String,
    pr: u64,
    head: String,
    jobs: Vec<IndependentJob>,
}

#[derive(Deserialize)]
struct IndependentJob {
    run: u64,
    id: u64,
    name: String,
    conclusion: Option<String>,
    steps: usize,
    checkout: Option<String>,
    runner_id: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Anchors {
    pub repository: String,
    pub pr: u64,
    pub commit: String,
    pub tree: String,
    pub ledger_sha256: String,
    pub independent_checkout_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_inventories: Option<Vec<artifacts::RunPin>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_sources_sha256: Option<String>,
}

#[derive(Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    ExactSuccess,
    CancelledBeforeSteps,
    JobFailure,
    OtherConclusion,
    IncompleteEvidence,
}

#[derive(Serialize)]
struct CheckedJob {
    workflow: String,
    name: String,
    id: u64,
    run: u64,
    attempt: u64,
    event: String,
    conclusion: Option<String>,
    checkout_sha: Option<String>,
    checkout_tree: Option<String>,
    step_count: usize,
    log_sha256: Option<String>,
    expected_artifact_uploads: usize,
    skipped_steps: Vec<String>,
    outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    carried_execution: Option<CarriedExecution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runner: Option<CheckedRunner>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fusion_shard_step: Option<&'static str>,
}

#[derive(Serialize)]
struct CheckedRunner {
    status: String,
    phase: &'static str,
    #[serde(flatten)]
    evidence: RunnerEvidence,
}

#[derive(Serialize)]
pub struct Audit {
    commit: String,
    tree: String,
    expected: usize,
    exact_successes: usize,
    observed_attempts: usize,
    jobs: Vec<CheckedJob>,
}

#[derive(Debug, Serialize)]
struct CarriedExecution {
    job: u64,
    attempt: u64,
    same_primary_log: bool,
}

fn carried_execution<'a>(
    job: &Job,
    candidates: impl Iterator<Item = &'a Job>,
) -> Option<CarriedExecution> {
    let runner = job.runner.as_ref()?;
    if job.conclusion.as_deref() != Some("success")
        || !runner.assigned()
        || runner.started_at.is_none()
        || runner.completed_at.is_none()
        || job.steps.is_empty()
    {
        return None;
    }
    // GitHub creates a new job record for an unaffected job in a partial
    // rerun. Its executor, wall-clock interval and recorded steps are carried
    // forward from the original execution.
    let original = candidates
        .filter(|prior| {
            prior.run_id == job.run_id
                && prior.run_attempt < job.run_attempt
                && prior.workflow == job.workflow
                && prior.name == job.name
                && prior.head_sha == job.head_sha
                && prior.event == job.event
                && prior.status == job.status
                && prior.conclusion == job.conclusion
                && prior.steps == job.steps
                && prior.runner.as_ref() == Some(runner)
        })
        .min_by_key(|prior| prior.run_attempt)?;
    Some(CarriedExecution {
        job: original.id,
        attempt: original.run_attempt,
        same_primary_log: job.log_sha256.as_ref().is_some_and(|hash| {
            original.log_sha256.as_ref() == Some(hash)
                && original.checkout_sha == job.checkout_sha
                && original.checkout_tree == job.checkout_tree
        }),
    })
}

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

fn known_id(value: &str, bytes: usize) -> bool {
    value.len() == 2 * bytes && value.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
}

fn checked_attempt(job: &Job, candidate: &str) -> bool {
    job.id > 0
        && job.run_id > 0
        && job.run_attempt > 0
        && matches!(job.event.as_str(), "pull_request" | "push")
        && job.head_sha == candidate
        && EXPECTED_JOBS.contains(&(job.workflow.as_str(), job.name.as_str()))
}

#[derive(Deserialize)]
struct StepPolicy {
    jobs: Vec<String>,
    required: Vec<String>,
    conditional: BTreeMap<String, Vec<String>>,
}

impl StepPolicy {
    fn required_for(&self, job: &str) -> impl Iterator<Item = &String> {
        self.required.iter().chain(
            self.conditional.iter().filter_map(move |(label, jobs)| {
                jobs.iter().any(|name| name == job).then_some(label)
            }),
        )
    }
}

fn step_policies() -> io::Result<Vec<StepPolicy>> {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../scripts/lab/memory-transfer/hosted-ci-steps.json"
    )))
    .map_err(io::Error::other)
}

/// Labels shared with the local Mac qualification plan. The labels do not
/// turn a local observation into a Hosted job.
pub fn required_steps(workflow: &str, job: &str) -> io::Result<Vec<String>> {
    if !EXPECTED_JOBS.contains(&(workflow, job)) {
        return Err(invalid("step request is outside the Hosted roster"));
    }
    let policies = step_policies()?;
    let policy = policies
        .iter()
        .find(|policy| policy.jobs.iter().any(|name| name == job))
        .ok_or_else(|| invalid("CI job has no required step policy"))?;
    Ok(policy.required_for(job).cloned().collect())
}

fn matches_step(label: &str, actual: &str) -> bool {
    if label == "upload-artifact" {
        actual.starts_with("Run actions/upload-artifact@")
    } else {
        actual == label
    }
}

fn checked_steps(job: &Job, policy: &StepPolicy, native_shard: bool) -> bool {
    let mut number = 0;
    let mut checkout_at = None;
    for step in &job.steps {
        if native_shard && step.name == FUSION_SHARD_LEGACY {
            return false;
        }
        let justified_skip = policy
            .conditional
            .iter()
            .any(|(label, jobs)| matches_step(label, &step.name) && !jobs.contains(&job.name));
        if step.number <= number
            || step.status != "completed"
            || !(step.conclusion.as_deref() == Some("success")
                || (justified_skip && step.conclusion.as_deref() == Some("skipped")))
        {
            return false;
        }
        number = step.number;
        if step.name.starts_with("Run actions/checkout@")
            && checkout_at.replace(step.number).is_some()
        {
            return false;
        }
    }

    checkout_at.is_some_and(|checkout| {
        policy.required_for(&job.name).all(|label| {
            let label = if native_shard && label == FUSION_SHARD_LEGACY {
                FUSION_SHARD_NATIVE
            } else {
                label
            };
            let mut matches = job
                .steps
                .iter()
                .filter(|step| matches_step(label, &step.name));
            matches.next().is_some_and(|step| {
                step.number > checkout && step.conclusion.as_deref() == Some("success")
            }) && matches.next().is_none()
        })
    })
}

pub fn audit(ledger_raw: &[u8], independent_raw: &[u8], anchors: &Anchors) -> io::Result<Audit> {
    if !(known_id(&anchors.commit, 20)
        && known_id(&anchors.tree, 20)
        && hash(ledger_raw) == parse_id(&anchors.ledger_sha256)?
        && hash(independent_raw) == parse_id(&anchors.independent_checkout_sha256)?)
    {
        return Err(invalid("CI provenance differs from its external anchors"));
    }
    let ledger: Ledger = serde_json::from_slice(ledger_raw)?;
    let independent: Independent = serde_json::from_slice(independent_raw)?;
    if ledger.commit != anchors.commit
        || ledger.tree != anchors.tree
        || independent.head != anchors.commit
        || independent.pr != anchors.pr
        || independent.repository != anchors.repository
    {
        return Err(invalid(
            "CI evidence belongs to a different repository or candidate",
        ));
    }
    let policies = step_policies()?;
    let mut attempts = BTreeMap::new();
    let mut latest = BTreeMap::new();
    let mut slots = BTreeSet::new();
    let mut workflow_runs = BTreeMap::new();
    let mut run_workflows = BTreeMap::new();
    let mut source_event = None;
    for job in &ledger.attempts {
        if workflow_runs
            .insert(job.workflow.as_str(), job.run_id)
            .is_some_and(|previous| previous != job.run_id)
            || run_workflows
                .insert(job.run_id, job.workflow.as_str())
                .is_some_and(|previous| previous != job.workflow)
            || source_event
                .replace(job.event.as_str())
                .is_some_and(|previous| previous != job.event)
        {
            return Err(invalid("CI workflow runs or event claims conflict"));
        }
        if !checked_attempt(job, &anchors.commit) || attempts.insert(job.id, job).is_some() {
            return Err(invalid("CI attempt identity is invalid or duplicated"));
        }
        let key = (job.workflow.as_str(), job.name.as_str());
        let current = latest.entry(key).or_insert(job);
        if current.run_id != job.run_id || !slots.insert((key, job.run_attempt)) {
            return Err(invalid(
                "CI attempts do not identify one workflow and job per run attempt",
            ));
        }
        if job.run_attempt > current.run_attempt {
            *current = job;
        }
    }
    let mut observations = BTreeMap::new();
    for job in independent.jobs {
        if observations.insert(job.id, job).is_some() {
            return Err(invalid("independent CI job ID is duplicated"));
        }
    }
    let mut roster = BTreeSet::new();
    let mut jobs = Vec::new();
    for job in ledger.latest {
        if !roster.insert((job.workflow.clone(), job.name.clone()))
            || latest
                .get(&(job.workflow.as_str(), job.name.as_str()))
                .copied()
                != Some(&job)
        {
            return Err(invalid(
                "CI job is duplicated or differs from its recorded attempt",
            ));
        }
        let observed = observations
            .remove(&job.id)
            .ok_or_else(|| invalid("independent CI job observation is missing"))?;
        if observed.name != job.name
            || observed.run != job.run_id
            || observed.conclusion != job.conclusion
            || observed.steps != job.steps.len()
            || observed
                .runner_id
                .is_some_and(|id| job.runner.as_ref().and_then(|runner| runner.id) != Some(id))
        {
            return Err(invalid("independent CI job and operator ledger disagree"));
        }
        let policy = policies
            .iter()
            .find(|policy| policy.jobs.contains(&job.name))
            .ok_or_else(|| invalid("CI job has no required step policy"))?;
        let native_shard = job.name == COMPUTE_CPU
            && job
                .steps
                .iter()
                .any(|step| step.name == FUSION_SHARD_NATIVE);
        let carried_execution = carried_execution(&job, attempts.values().copied());
        let outcome = match job.conclusion.as_deref() {
            Some("success")
                if job.status == "completed"
                    && job.runner.as_ref().is_none_or(RunnerEvidence::assigned)
                    && job.checkout_sha.as_deref() == Some(&anchors.commit)
                    && job.checkout_tree.as_deref() == Some(&anchors.tree)
                    && observed
                        .checkout
                        .as_deref()
                        .and_then(|line| line.split_whitespace().last())
                        == Some(&anchors.commit)
                    && job
                        .log_sha256
                        .as_deref()
                        .is_some_and(|pin| known_id(pin, 32))
                    && !job.observations_before_first_step
                    && carried_execution
                        .as_ref()
                        .is_none_or(|copy| copy.same_primary_log)
                    && checked_steps(&job, policy, native_shard) =>
            {
                Outcome::ExactSuccess
            }
            Some("success") => Outcome::IncompleteEvidence,
            Some("cancelled")
                if job.steps.is_empty()
                    && job.observations_before_first_step
                    && observed.checkout.is_none() =>
            {
                Outcome::CancelledBeforeSteps
            }
            Some("failure" | "timed_out") => Outcome::JobFailure,
            _ => Outcome::OtherConclusion,
        };
        let skipped_steps = job
            .steps
            .iter()
            .filter(|step| step.conclusion.as_deref() == Some("skipped"))
            .map(|step| step.name.clone())
            .collect();
        let expected_artifact_uploads = job
            .steps
            .iter()
            .filter(|step| {
                step.conclusion.as_deref() == Some("success")
                    && (step.name.starts_with("Upload ")
                        || matches_step("upload-artifact", &step.name))
            })
            .count();
        let runner = job.runner.map(|evidence| CheckedRunner {
            phase: evidence.phase(&job.status, job.steps.len()),
            status: job.status,
            evidence,
        });
        jobs.push(CheckedJob {
            workflow: job.workflow,
            name: job.name,
            id: job.id,
            run: job.run_id,
            attempt: job.run_attempt,
            event: job.event,
            conclusion: job.conclusion,
            checkout_sha: job.checkout_sha,
            checkout_tree: job.checkout_tree,
            step_count: job.steps.len(),
            log_sha256: job.log_sha256,
            expected_artifact_uploads,
            skipped_steps,
            outcome,
            carried_execution,
            runner,
            fusion_shard_step: native_shard.then_some(FUSION_SHARD_NATIVE),
        });
    }
    if !observations.is_empty() || roster.len() != EXPECTED_JOBS.len() {
        return Err(invalid(
            "independent CI roster differs from the required jobs",
        ));
    }
    let exact_successes = jobs
        .iter()
        .filter(|job| job.outcome == Outcome::ExactSuccess)
        .count();
    Ok(Audit {
        commit: ledger.commit,
        tree: ledger.tree,
        expected: EXPECTED_JOBS.len(),
        exact_successes,
        observed_attempts: attempts.len(),
        jobs,
    })
}

#[derive(Serialize)]
struct UploadedArtifact {
    id: u64,
    name: String,
    sha256: String,
}

#[derive(Serialize)]
pub struct LogChecks {
    pub jobs_verified: usize,
    uploads_by_job: BTreeMap<u64, Vec<UploadedArtifact>>,
}

fn logged_uploads(text: &str) -> io::Result<Vec<UploadedArtifact>> {
    let mut uploads = Vec::new();
    let mut digest = None;
    for message in text
        .lines()
        .filter_map(|line| line.split_once(' ').map(|(_, tail)| tail))
    {
        if let Some(pin) = message.strip_prefix("SHA256 digest of uploaded artifact is ") {
            let pin = pin.trim();
            if !known_id(pin, 32) || digest.replace(pin).is_some() {
                return Err(invalid(
                    "CI artifact upload has an invalid or repeated digest",
                ));
            }
        } else if let Some((name, detail)) = message
            .strip_prefix("Artifact ")
            .and_then(|rest| rest.split_once(" has been successfully uploaded!"))
        {
            let Some(id) = detail
                .split_once("Artifact ID is ")
                .and_then(|(_, value)| value.trim().parse::<u64>().ok())
                .filter(|id| *id > 0)
            else {
                return Err(invalid("CI artifact upload is missing its ID"));
            };
            let sha256 = digest
                .take()
                .ok_or_else(|| invalid("CI artifact upload has no digest"))?;
            if name.is_empty() {
                return Err(invalid("CI artifact upload has no name"));
            }
            uploads.push(UploadedArtifact {
                id,
                name: name.to_owned(),
                sha256: sha256.to_owned(),
            });
        }
    }
    if digest.is_some() {
        return Err(invalid("CI artifact digest lacks a completed upload"));
    }
    Ok(uploads)
}

fn verify_fusion_shard_log(text: &str, native: bool, commit: &str, tree: &str) -> io::Result<()> {
    let mut legacy = 0;
    let mut command = None;
    let mut checkout = None;
    let mut result = None;
    for (line, message) in text
        .lines()
        .filter_map(|line| line.split_once(' ').map(|(_, message)| message))
        .enumerate()
    {
        let message = message.strip_prefix("\x1b[36;1m").unwrap_or(message);
        let message = message.strip_suffix("\x1b[0m").unwrap_or(message);
        if message.strip_prefix("##[group]") == Some(FUSION_SHARD_LEGACY) {
            legacy += 1;
        } else if message == FUSION_SHARD_COMMAND {
            if command.replace(line).is_some() {
                return Err(invalid("CI repeats the native Fusion shard invocation"));
            }
        } else if let Some(observed) = message.strip_prefix("KVALAH_FUSION_SHARD_CHECKOUT ") {
            if checkout.replace((line, observed)).is_some() {
                return Err(invalid("CI repeats the native Fusion shard checkout"));
            }
        } else if let Some(raw) = message.strip_prefix("KVALAH_FUSION_SHARD ")
            && result.replace((line, raw)).is_some()
        {
            return Err(invalid("CI repeats the native Fusion shard result"));
        }
    }
    if !native {
        return if legacy == 1 && command.is_none() && checkout.is_none() && result.is_none() {
            Ok(())
        } else {
            Err(invalid(
                "legacy Fusion shard step has no unambiguous primary log",
            ))
        };
    }
    let (Some(command), Some((checkout, observed)), Some((result, raw))) =
        (command, checkout, result)
    else {
        return Err(invalid(
            "native Fusion shard command, checkout or result is missing",
        ));
    };
    if legacy != 0
        || !(command < checkout && checkout < result)
        || observed != format!("{commit} {tree}")
    {
        return Err(invalid(
            "native Fusion shard log belongs to another checkout or workflow",
        ));
    }
    let proof = crate::pilot_score::parse_unique_json(raw.as_bytes())?;
    if proof["classification"] != "MEASURED"
        || proof["shape"] != serde_json::json!([64, 128])
        || proof["artifact_bytes"] != 98_584
        || proof["tensor_payload_bytes"] != 98_304
        || proof["chunks"] != 1
        || proof["exact_expected_sha256"]
            != "6f96077483bc80f531d9249504c2bf94fd1588b5b9e0ca694a7dfda04d576225"
        || proof["frozen_sha256"]
            != "9a193a0a59af1baa03ad6b6c57ff7b83e96b8aa6dd16d215cf3605f384c43ebd"
        || proof["memory_scope"]
            != "process samples immediately before and after the bounded file reducer"
        || ["rss_before_bytes", "rss_after_bytes"]
            .iter()
            .any(|field| proof[*field].as_u64().unwrap_or(0) == 0)
        || ["setup_ms", "reducer_ms"]
            .iter()
            .any(|field| !proof[*field].as_f64().is_some_and(|ms| ms >= 0.0))
    {
        return Err(invalid(
            "native Fusion shard output differs from the registered fixture",
        ));
    }
    Ok(())
}

fn verify_job_drain_log(text: &str) -> io::Result<()> {
    let messages = || {
        text.lines()
            .filter_map(|line| line.split_once(' ').map(|(_, message)| message))
            .map(|message| {
                let message = message.strip_prefix("\x1b[36;1m").unwrap_or(message);
                message.strip_suffix("\x1b[0m").unwrap_or(message).trim()
            })
    };
    if messages()
        .filter(|line| *line == RUST_JOB_DRAIN_COMMAND)
        .count()
        != 1
    {
        return Err(invalid(
            "native Windows Job drain invocation missing or repeated",
        ));
    }
    let mut tests = messages()
        .skip_while(|line| *line != RUST_JOB_DRAIN_COMMAND)
        .skip(1)
        .take_while(|line| !line.starts_with("##[group]Run "))
        .skip_while(|line| {
            !(line.starts_with("Running unittests") && line.contains("kvalah_platform-"))
        });
    if tests.next().is_none() {
        return Err(invalid("native Windows Job drain test harness did not run"));
    }
    let mut passed = BTreeSet::new();
    let mut confirmed = false;
    for line in tests {
        if let Some((case, result)) = line
            .strip_prefix("test appcontainer::tests::")
            .and_then(|test| test.split_once(" ... "))
            && JOB_DRAIN_CASES.contains(&case)
        {
            if result != "ok" || confirmed || !passed.insert(case) {
                return Err(invalid(
                    "native Windows Job drain test failed, repeated or out of order",
                ));
            }
            continue;
        }
        if line.starts_with("test result:") {
            if confirmed
                || passed.len() != JOB_DRAIN_CASES.len()
                || !line.starts_with("test result: ok. 3 passed; 0 failed; 0 ignored;")
            {
                return Err(invalid("native Windows Job drain tests did not all pass"));
            }
            confirmed = true;
        }
    }
    if !confirmed {
        return Err(invalid("native Windows Job drain test result missing"));
    }
    Ok(())
}

/// Replays the relevant portions of the original job logs for jobs that can
/// be credited. The operator and independent checkout inventories must also agree.
pub fn verify_job_logs(
    audit: &Audit,
    workflows: Option<&sources::Review>,
    mut read_log: impl FnMut(u64) -> io::Result<Vec<u8>>,
) -> io::Result<LogChecks> {
    let mut checked = LogChecks {
        jobs_verified: 0,
        uploads_by_job: BTreeMap::new(),
    };
    let mut artifact_ids = BTreeSet::new();
    for job in audit
        .jobs
        .iter()
        .filter(|job| job.outcome == Outcome::ExactSuccess)
    {
        let raw = read_log(job.id)?;
        let pin = job
            .log_sha256
            .as_deref()
            .ok_or_else(|| invalid("missing job log pin"))?;
        let text = String::from_utf8_lossy(&raw);
        if hash(&raw) != parse_id(pin)? || checkout_in_log(&text) != Some(&audit.commit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("CI log digest or checkout differs for {}", job.id),
            ));
        }
        if let Some(original) = &job.carried_execution
            && (!original.same_primary_log || read_log(original.job)? != raw)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "CI carried job {} differs from original {}",
                    job.id, original.job
                ),
            ));
        }
        let uploads = logged_uploads(&text)?;
        if job.workflow == ".github/workflows/rust01.yml"
            && job.name == WINDOWS_NATIVE
            && workflows.is_some_and(|workflow| workflow.rust_job_drain)
        {
            verify_job_drain_log(&text)?;
        }
        if job.name == COMPUTE_CPU {
            let native = job.fusion_shard_step.is_some();
            verify_fusion_shard_log(&text, native, &audit.commit, &audit.tree)?;
            if native
                && !uploads
                    .iter()
                    .any(|upload| upload.name == "compute-cpu-test-log")
            {
                return Err(invalid("native Fusion shard upload is missing"));
            }
        }
        if uploads.len() != job.expected_artifact_uploads
            || uploads.iter().any(|upload| !artifact_ids.insert(upload.id))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("CI artifact upload receipts differ for {}", job.id),
            ));
        }
        if !uploads.is_empty() {
            checked.uploads_by_job.insert(job.id, uploads);
        }
        checked.jobs_verified += 1;
    }
    Ok(checked)
}

fn require_all_jobs(audit: &Audit) -> io::Result<()> {
    if audit.exact_successes != audit.expected || audit.jobs.len() != audit.expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "CI primary evidence credits {}/{} exact jobs",
                audit.exact_successes, audit.expected
            ),
        ));
    }
    Ok(())
}

pub fn require_complete(audit: &Audit, summary: &serde_json::Value) -> io::Result<()> {
    require_all_jobs(audit)?;
    let summary = summary
        .as_array()
        .filter(|jobs| jobs.len() == audit.expected)
        .ok_or_else(|| invalid("CI job summary is missing or incomplete"))?;
    for job in &audit.jobs {
        if !summary.iter().any(|row| {
            row["id"].as_u64() == Some(job.id)
                && row["workflow"].as_str() == Some(job.workflow.as_str())
                && row["name"].as_str() == Some(job.name.as_str())
                && row["conclusion"].as_str() == job.conclusion.as_deref()
                && row["head_sha"] == audit.commit
                && row["checkout_sha"].as_str() == job.checkout_sha.as_deref()
                && row["checkout_tree"].as_str() == job.checkout_tree.as_deref()
                && match (row.get("run_id"), row.get("run_attempt"), row.get("event")) {
                    (None, None, None) => true, // Historical summaries omit execution metadata.
                    (Some(run), Some(attempt), Some(event)) => {
                        run.as_u64() == Some(job.run)
                            && attempt.as_u64() == Some(job.attempt)
                            && event.as_str() == Some(job.event.as_str())
                    }
                    _ => false,
                }
                && row.get("carried_execution").is_none_or(|origin| {
                    serde_json::to_value(&job.carried_execution)
                        .is_ok_and(|actual| origin == &actual)
                })
        }) {
            return Err(invalid("CI summary differs from the verified attempts"));
        }
    }
    Ok(())
}

pub fn verify_sources(
    audit: &Audit,
    primary: &Anchors,
    raw: Option<&[u8]>,
) -> io::Result<Option<sources::Review>> {
    let compute = audit.jobs.iter().find(|job| job.name == COMPUTE_CPU);
    let uses_native_shard = compute.is_some_and(|job| job.fusion_shard_step.is_some());
    let (pin, raw) = match (primary.workflow_sources_sha256.as_deref(), raw) {
        (Some(pin), Some(raw)) => (pin, raw),
        (None, None) if !uses_native_shard => return Ok(None),
        _ => {
            return Err(invalid(
                "CI workflow Git objects or their independent digest are missing",
            ));
        }
    };
    if hex(&hash(raw)) != pin {
        return Err(invalid(
            "CI workflow source archive differs from its digest",
        ));
    }
    let review = sources::review(raw, &audit.commit, &audit.tree)?;
    if (uses_native_shard || compute.is_some_and(|job| job.outcome == Outcome::ExactSuccess))
        && uses_native_shard != review.rust_shard
    {
        return Err(invalid(
            "recorded Fusion shard step differs from its workflow at checkout",
        ));
    }
    Ok(Some(review))
}

/// An offline staging result. A verified job roster confers no authority.
pub fn stage_document(
    ledger: &[u8],
    checkouts: &[u8],
    primary: &Anchors,
    scope: &crate::campaign_evidence::Scope,
    workflow_sources: Option<&[u8]>,
    read_log: impl FnMut(u64) -> io::Result<Vec<u8>>,
    read_artifacts: impl FnMut(u64) -> io::Result<Vec<u8>>,
) -> io::Result<serde_json::Value> {
    if primary.commit != scope.commit
        || primary.tree != scope.tree
        || !primary.repository.eq_ignore_ascii_case("AranAragan/kvalah")
        || primary.pr == 0
        || !known_id(&scope.desktop, 32)
        || !known_id(&scope.helper, 32)
        || scope.protocol != crate::campaign_readiness::PROTOCOL_DOCUMENT
    {
        return Err(invalid(
            "CI input scope differs from the candidate and protocol",
        ));
    }
    let audited = audit(ledger, checkouts, primary)?;
    require_all_jobs(&audited)?;
    let workflows = verify_sources(&audited, primary, workflow_sources)?;
    let logs = verify_job_logs(&audited, workflows.as_ref(), read_log)?;
    if let Some(pins) = &primary.artifact_inventories {
        artifacts::verify(&audited, &logs, pins, read_artifacts)?;
    }
    let jobs: Vec<_> = audited
        .jobs
        .iter()
        .map(|job| {
            serde_json::json!({
                "id": job.id,
                "workflow": job.workflow,
                "name": job.name,
                "conclusion": job.conclusion,
                "head_sha": audited.commit,
                "checkout_sha": job.checkout_sha,
                "checkout_tree": job.checkout_tree,
                "run_id": job.run,
                "run_attempt": job.attempt,
                "event": job.event,
                "carried_execution": job.carried_execution,
            })
        })
        .collect();
    Ok(serde_json::json!({ "scope": scope, "primary": primary, "jobs": jobs }))
}

fn checkout_in_log(text: &str) -> Option<&str> {
    let mut lines = text.lines();
    let mut observed = None;
    while let Some(line) = lines.next() {
        if line.contains("[command]")
            && (line.contains("log -1 --format=%H") || line.contains("log -1 --format='%H'"))
        {
            let commit = lines.next()?.split_whitespace().last()?;
            if !known_id(commit, 20) || observed.is_some_and(|prior| prior != commit) {
                return None;
            }
            observed = Some(commit);
        }
    }
    observed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shard_log(commit: &str, tree: &str) -> String {
        let report = json!({
            "classification":"MEASURED", "shape":[64,128], "artifact_bytes":98584,
            "tensor_payload_bytes":98304, "chunks":1,
            "exact_expected_sha256":"6f96077483bc80f531d9249504c2bf94fd1588b5b9e0ca694a7dfda04d576225",
            "frozen_sha256":"9a193a0a59af1baa03ad6b6c57ff7b83e96b8aa6dd16d215cf3605f384c43ebd",
            "memory_scope":"process samples immediately before and after the bounded file reducer",
            "rss_before_bytes":1000, "rss_after_bytes":1001, "reducer_ms":0.5, "setup_ms":1,
        });
        format!(
            "0 \x1b[36;1m{FUSION_SHARD_COMMAND}\x1b[0m\n0 KVALAH_FUSION_SHARD_CHECKOUT {commit} {tree}\n0 KVALAH_FUSION_SHARD {report}\n"
        )
    }

    fn job_drain_log() -> String {
        let mut log = format!(
            "0 \x1b[36;1m  {RUST_JOB_DRAIN_COMMAND}\x1b[0m\n0 test result: ok. 2 passed; 0 failed; 0 ignored;\n0      Running unittests src\\lib.rs (target\\debug\\deps\\kvalah_platform-fixture.exe)\n"
        );
        for case in JOB_DRAIN_CASES {
            log.push_str(&format!("0 test appcontainer::tests::{case} ... ok\n"));
        }
        log.push_str("0 test result: ok. 3 passed; 0 failed; 0 ignored; 18 filtered out\n");
        log
    }

    #[test]
    fn native_job_drain_checks_each_case_in_the_anchored_workflow_step() -> io::Result<()> {
        let log = job_drain_log();
        verify_job_drain_log(&log)?;
        let first = format!(
            "0 test appcontainer::tests::{} ... ok\n",
            JOB_DRAIN_CASES[0]
        );
        for invalid in [
            log.replace(RUST_JOB_DRAIN_COMMAND, LEGACY_JOB_DRAIN_COMMAND),
            log.replace(&first, ""),
            log.replace(&first, &format!("{first}{first}")),
            log.replace(&first, &format!("0 ##[group]Run a different step\n{first}")),
            log.replace("3 passed", "0 passed"),
            log.replace(&first, &first.replace("... ok", "... FAILED")),
        ] {
            assert!(verify_job_drain_log(&invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn native_fusion_shard_needs_a_single_scoped_invocation_and_exact_output() -> io::Result<()> {
        let commit = "a".repeat(40);
        let tree = "b".repeat(40);
        let good = shard_log(&commit, &tree);
        let legacy = format!("0 ##[group]{FUSION_SHARD_LEGACY}\n");
        verify_fusion_shard_log(&good, true, &commit, &tree)?;
        verify_fusion_shard_log(&legacy, false, &commit, &tree)?;
        for changed in [
            good.replace(FUSION_SHARD_COMMAND, "true"),
            good.replace("98584", "98585"),
            good.replace("MEASURED", "NOT_RUN"),
            good.replace("1000", "0"),
            good.replace("\"chunks\":1", "\"chunks\":2,\"chunks\":1"),
            good.replace(&tree, &"c".repeat(40)),
            good.lines().rev().map(|line| format!("{line}\n")).collect(),
            format!("{good}{good}"),
            format!("{legacy}{good}"),
            legacy,
        ] {
            assert_ne!(changed, good);
            assert!(verify_fusion_shard_log(&changed, true, &commit, &tree).is_err());
        }
        assert!(verify_fusion_shard_log(&good, false, &commit, &tree).is_err());
        Ok(())
    }

    #[test]
    fn stages_only_complete_verified_ci_and_correlates_execution_fields() -> io::Result<()> {
        stage_complete_roster(false)?;
        stage_complete_roster(true)
    }

    fn stage_complete_roster(native_shard: bool) -> io::Result<()> {
        use crate::campaign_evidence::Scope;
        let (workflow_sources, commit, tree) = if native_shard {
            let (raw, commit, tree) = sources::fixture()?;
            (Some(raw), commit, tree)
        } else {
            (None, "a".repeat(40), "b".repeat(40))
        };
        let scope = Scope {
            commit,
            tree,
            desktop: "c".repeat(64),
            helper: "d".repeat(64),
            protocol: crate::campaign_readiness::PROTOCOL_DOCUMENT.into(),
        };
        let mut logs = BTreeMap::new();
        let mut jobs = Vec::<Job>::new();
        let mut observations = Vec::new();
        let mut run_ids = BTreeMap::new();
        let mut api = BTreeMap::<u64, Vec<serde_json::Value>>::new();
        let mut artifact_id = 1;
        for (offset, &(workflow, name)) in EXPECTED_JOBS.iter().enumerate() {
            let id = offset as u64 + 1;
            let run_id = *run_ids.entry(workflow).or_insert(100 + id);
            let uploaded = api.entry(run_id).or_default();
            let mut log = format!("[command] git log -1 --format=%H\n{}\n", scope.commit);
            if native_shard && name == WINDOWS_NATIVE {
                log.push_str(&job_drain_log());
            }
            let mut steps = vec![Step {
                name: "Run actions/checkout@fixture".into(),
                status: "completed".into(),
                conclusion: Some("success".into()),
                number: 1,
            }];
            for (index, label) in required_steps(workflow, name)?.into_iter().enumerate() {
                let label = match label.as_str() {
                    FUSION_SHARD_LEGACY if native_shard => {
                        log.push_str(&shard_log(&scope.commit, &scope.tree));
                        FUSION_SHARD_NATIVE.into()
                    }
                    FUSION_SHARD_LEGACY => {
                        log.push_str(&format!("0 ##[group]{FUSION_SHARD_LEGACY}\n"));
                        label
                    }
                    "upload-artifact" => "Run actions/upload-artifact@fixture".into(),
                    _ => label,
                };
                if label.starts_with("Upload ") || matches_step("upload-artifact", &label) {
                    let digest = "f".repeat(64);
                    let name = if label == "Upload CPU test log" {
                        "compute-cpu-test-log".into()
                    } else {
                        format!("item-{artifact_id}")
                    };
                    log.push_str(&format!(
                        "0 SHA256 digest of uploaded artifact is {digest}\n0 Artifact {name} has been successfully uploaded! Artifact ID is {artifact_id}\n",
                    ));
                    uploaded.push(json!({
                        "id":artifact_id,"name":name,"size_in_bytes":1,"digest":format!("sha256:{digest}"),
                        "workflow_run":{
                            "id":run_id,"head_sha":scope.commit,
                            "repository_id":artifacts::REPOSITORY,"head_repository_id":artifacts::REPOSITORY
                        }
                    }));
                    artifact_id += 1;
                }
                steps.push(Step {
                    name: label,
                    status: "completed".into(),
                    conclusion: Some("success".into()),
                    number: index as u64 + 2,
                });
            }
            let sha = crate::hex(&hash(log.as_bytes()));
            logs.insert(id, log.into_bytes());
            jobs.push(Job {
                id,
                run_id,
                run_attempt: 1,
                event: "pull_request".into(),
                name: name.into(),
                head_sha: scope.commit.clone(),
                workflow: workflow.into(),
                status: "completed".into(),
                conclusion: Some("success".into()),
                checkout_sha: Some(scope.commit.clone()),
                checkout_tree: Some(scope.tree.clone()),
                log_sha256: Some(sha),
                observations_before_first_step: false,
                runner: None,
                steps,
            });
            observations.push(json!({
                "run": run_id, "id": id, "name": name, "conclusion": "success",
                "steps": jobs.last().unwrap().steps.len(), "checkout": scope.commit,
            }));
        }

        let ledger = serde_json::to_vec(&json!({
            "commit": scope.commit, "tree": scope.tree, "latest": jobs, "attempts": jobs,
        }))?;
        let checkout = serde_json::to_vec(&json!({
            "repository": "AranAragan/kvalah", "pr": 37, "head": scope.commit, "jobs": observations,
        }))?;
        let inventories = api
            .iter()
            .map(|(run, artifacts)| {
                Ok((
                    *run,
                    serde_json::to_vec(
                        &json!({"total_count":artifacts.len(),"artifacts":artifacts}),
                    )?,
                ))
            })
            .collect::<io::Result<BTreeMap<_, _>>>()?;
        let pins = |inventories: &BTreeMap<_, Vec<u8>>| {
            inventories
                .iter()
                .map(|(&run, bytes)| artifacts::RunPin {
                    run,
                    sha256: crate::hex(&hash(bytes)),
                })
                .collect::<Vec<_>>()
        };
        let anchors = Anchors {
            repository: "AranAragan/kvalah".into(),
            pr: 37,
            commit: scope.commit.clone(),
            tree: scope.tree.clone(),
            ledger_sha256: crate::hex(&hash(&ledger)),
            independent_checkout_sha256: crate::hex(&hash(&checkout)),
            artifact_inventories: Some(pins(&inventories)),
            workflow_sources_sha256: workflow_sources.as_deref().map(|raw| hex(&hash(raw))),
        };
        let read = |id| {
            logs.get(&id)
                .cloned()
                .ok_or_else(|| invalid("fixture log missing"))
        };
        let read_api = |run| {
            inventories
                .get(&run)
                .cloned()
                .ok_or_else(|| invalid("fixture inventory missing"))
        };
        let mut document = stage_document(
            &ledger,
            &checkout,
            &anchors,
            &scope,
            workflow_sources.as_deref(),
            read,
            read_api,
        )?;
        let audited = audit(&ledger, &checkout, &anchors)?;
        if native_shard {
            assert!(verify_sources(&audited, &anchors, None).is_err());
            let mut foreign = workflow_sources.clone().unwrap();
            foreign.push(b' ');
            assert!(verify_sources(&audited, &anchors, Some(&foreign)).is_err());
        }
        require_complete(&audited, &document["jobs"])?;
        let checked_workflows = verify_sources(&audited, &anchors, workflow_sources.as_deref())?;
        let checked_logs = verify_job_logs(&audited, checked_workflows.as_ref(), read)?;
        let run_pins = anchors.artifact_inventories.as_deref().unwrap();
        let checked_artifacts = artifacts::verify(&audited, &checked_logs, run_pins, read_api)?;
        assert_eq!(checked_artifacts.uploads_verified, artifact_id - 1);
        assert_eq!(checked_artifacts.other_artifacts, 0);
        assert!(artifacts::verify(&audited, &checked_logs, &run_pins[1..], read_api).is_err());
        let (&run, existing) = api
            .iter()
            .find(|(_, artifacts)| !artifacts.is_empty())
            .unwrap();
        for (field, changed) in [
            ("name", json!("other name")),
            ("digest", json!(format!("sha256:{}", "0".repeat(64)))),
            (
                "workflow_run",
                json!({"id":run,"head_sha":"d".repeat(40),
                "repository_id":artifacts::REPOSITORY,"head_repository_id":artifacts::REPOSITORY}),
            ),
        ] {
            let mut changed_inventory = existing.clone();
            changed_inventory[0][field] = changed;
            let mut modified = inventories.clone();
            modified.insert(
                run,
                serde_json::to_vec(&json!({
                    "total_count":changed_inventory.len(),"artifacts":changed_inventory,
                }))?,
            );
            assert!(
                artifacts::verify(&audited, &checked_logs, &pins(&modified), |run| {
                    Ok(modified[&run].clone())
                })
                .is_err(),
                "{field}"
            );
        }
        document["jobs"][0]["run_attempt"] = json!(2);
        assert!(require_complete(&audited, &document["jobs"]).is_err());
        for job in document["jobs"].as_array_mut().unwrap() {
            let job = job.as_object_mut().unwrap();
            for field in ["run_id", "run_attempt", "event", "carried_execution"] {
                job.remove(field);
            }
        }
        require_complete(&audited, &document["jobs"])?;
        logs.remove(&1);
        assert!(
            stage_document(
                &ledger,
                &checkout,
                &anchors,
                &scope,
                workflow_sources.as_deref(),
                |id| logs
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| invalid("fixture log missing")),
                read_api
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn copied_rerun_record_requires_the_original_execution_log() -> io::Result<()> {
        let sha = "6".repeat(40);
        let tree = "7".repeat(40);
        let evidence = format!("[command] git log -1 --format=%H\n{sha}\n").into_bytes();
        let log = crate::hex(&hash(&evidence));
        let record = |id: u64, attempt: u64| -> io::Result<Job> {
            Ok(serde_json::from_value(json!({
                "id": id, "run_id": 13, "run_attempt": attempt, "event": "pull_request",
                "name": "offload (macos-26)", "head_sha": sha, "workflow": ".github/workflows/offload-native.yml",
                "status": "completed", "conclusion": "success",
                "steps": [{"name": "Set up job", "status": "completed", "conclusion": "success", "number": 1}],
                "checkout_sha": sha, "checkout_tree": tree, "log_sha256": log,
                "observations_before_first_step": false,
                "runner": {"id":42,"started_at":"2026-12-23T22:46:14Z","completed_at":"2026-12-23T22:53:59Z"}
            }))?)
        };

        let original = record(5, 1)?;
        let mut mirror = record(8, 2)?;
        let origin = carried_execution(&mirror, std::iter::once(&original)).unwrap();
        assert_eq!((origin.job, origin.attempt), (5, 1));
        assert!(origin.same_primary_log);
        let audit = Audit {
            commit: sha.clone(),
            tree: tree.clone(),
            expected: 1,
            exact_successes: 1,
            observed_attempts: 2,
            jobs: vec![CheckedJob {
                workflow: mirror.workflow.clone(),
                name: mirror.name.clone(),
                id: mirror.id,
                run: mirror.run_id,
                attempt: mirror.run_attempt,
                event: mirror.event.clone(),
                conclusion: mirror.conclusion.clone(),
                checkout_sha: mirror.checkout_sha.clone(),
                checkout_tree: mirror.checkout_tree.clone(),
                step_count: 1,
                log_sha256: Some(log),
                expected_artifact_uploads: 0,
                skipped_steps: Vec::new(),
                outcome: Outcome::ExactSuccess,
                carried_execution: Some(origin),
                runner: None,
                fusion_shard_step: None,
            }],
        };
        let mut seen = BTreeSet::new();
        let checked = verify_job_logs(&audit, None, |id| {
            seen.insert(id);
            Ok(evidence.clone())
        })?;
        assert_eq!(checked.jobs_verified, 1);
        assert_eq!(seen, BTreeSet::from([5, 8]));
        assert!(
            verify_job_logs(&audit, None, |id| {
                Ok(if id == 5 {
                    Vec::new()
                } else {
                    evidence.clone()
                })
            })
            .is_err()
        );

        mirror.log_sha256 = None;
        assert!(
            !carried_execution(&mirror, std::iter::once(&original))
                .unwrap()
                .same_primary_log
        );
        mirror.runner.as_mut().unwrap().started_at = Some("2026-12-23T23:54:00Z".into());
        assert!(carried_execution(&mirror, std::iter::once(&original)).is_none());
        Ok(())
    }
}
