//! Cross-check the operator's Hosted CI ledger against separately collected job data.
use crate::{campaign_evidence::EXPECTED_JOBS, hash, parse_id};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

#[derive(Deserialize)]
struct Ledger {
    commit: String,
    tree: String,
    latest: Vec<Job>,
    attempts: Vec<Job>,
}

#[derive(Deserialize, PartialEq, Eq)]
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
}

#[derive(Deserialize, PartialEq, Eq)]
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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Anchors {
    pub repository: String,
    pub pr: u64,
    pub commit: String,
    pub tree: String,
    pub ledger_sha256: String,
    pub independent_checkout_sha256: String,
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
    skipped_steps: Vec<String>,
    outcome: Outcome,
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

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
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

fn checked_steps(job: &Job) -> bool {
    let mut numbers = BTreeSet::new();
    let mut checked_out = false;
    let mut work_executed = false;
    for step in &job.steps {
        if step.number == 0
            || !numbers.insert(step.number)
            || step.status != "completed"
            || !matches!(step.conclusion.as_deref(), Some("success" | "skipped"))
        {
            return false;
        }
        if step.name.starts_with("Run actions/checkout@") {
            checked_out = step.conclusion.as_deref() == Some("success");
        } else if checked_out
            && !step.name.starts_with("Post Run ")
            && step.name != "Complete job"
            && step.conclusion.as_deref() == Some("success")
        {
            work_executed = true;
        }
    }
    checked_out && work_executed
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
    let mut attempts = BTreeMap::new();
    for job in &ledger.attempts {
        if !checked_attempt(job, &anchors.commit) || attempts.insert(job.id, job).is_some() {
            return Err(invalid("CI attempt identity is invalid or duplicated"));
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
            || attempts.get(&job.id).copied() != Some(&job)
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
        {
            return Err(invalid("independent CI job and operator ledger disagree"));
        }
        let outcome = match job.conclusion.as_deref() {
            Some("success")
                if job.status == "completed"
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
                    && checked_steps(&job) =>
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
            skipped_steps,
            outcome,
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
