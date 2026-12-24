//! Build an operator ledger from the raw GitHub responses and job logs.
use super::{Job, RunnerEvidence, Step, checked_attempt, checkout_in_log, invalid, known_id};
use crate::{campaign_evidence::EXPECTED_JOBS, hash, hex};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    repository: String,
    commit: String,
    tree: String,
    event: String,
}

#[derive(Deserialize)]
struct GitCommit {
    sha: String,
    tree: GitTree,
}

#[derive(Deserialize)]
struct GitTree {
    sha: String,
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

#[derive(Deserialize, Serialize)]
struct WorkflowRun {
    id: u64,
    path: String,
    event: String,
    head_sha: String,
    run_attempt: u64,
    status: String,
    conclusion: Option<String>,
    #[serde(skip_serializing)]
    repository: Repository,
}

#[derive(Deserialize)]
struct RawJob {
    id: u64,
    run_id: u64,
    run_attempt: u64,
    name: String,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
    steps: Vec<Step>,
    runner_id: Option<u64>,
    started_at: Option<String>,
    completed_at: Option<String>,
    check_run_url: Option<String>,
}

#[derive(Deserialize)]
struct Annotation {
    annotation_level: String,
    message: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AnnotationResponse {
    SinglePage(Vec<Annotation>),
    Pages(Vec<Vec<Annotation>>),
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum RunnerFailure {
    NotAcquired,
    ExecutionTimeout,
}

#[derive(Serialize)]
struct RunnerDiagnostic {
    job: u64,
    run: u64,
    attempt: u64,
    check_run: u64,
    annotations_sha256: String,
    failure: RunnerFailure,
}

fn check_run_id(repository: &str, url: &str) -> io::Result<u64> {
    let prefix = format!("https://api.github.com/repos/{repository}/check-runs/");
    let id = url
        .strip_prefix(&prefix)
        .and_then(|value| {
            let id: u64 = value.parse().ok()?;
            (id != 0 && id.to_string() == value).then_some(id)
        })
        .ok_or_else(|| invalid("check run URL belongs to another repository or is invalid"))?;
    Ok(id)
}

fn runner_failure(job: &Job, raw: &[u8]) -> io::Result<Option<RunnerFailure>> {
    let annotations = match serde_json::from_slice(raw)? {
        AnnotationResponse::SinglePage(rows) => rows,
        AnnotationResponse::Pages(pages) => pages.into_iter().flatten().collect(),
    };
    let mut not_acquired = false;
    let mut execution_timeout = false;
    for record in annotations
        .iter()
        .filter(|row| row.annotation_level == "failure")
    {
        not_acquired |= record.message
            == "The job was not acquired by Runner of type hosted even after multiple attempts";
        execution_timeout |= record
            .message
            .starts_with("The job has exceeded the maximum execution time of ");
    }
    let Some(runner) = &job.runner else {
        return Ok(None);
    };
    if job.status != "completed" || runner.started_at.is_none() || runner.completed_at.is_none() {
        return Ok(None);
    }
    match (not_acquired, execution_timeout, job.conclusion.as_deref()) {
        (true, false, Some("cancelled" | "failure"))
            if runner.id == Some(0) && job.steps.is_empty() =>
        {
            Ok(Some(RunnerFailure::NotAcquired))
        }
        (false, true, Some("cancelled" | "timed_out" | "failure"))
            if runner.assigned()
                && job.log_sha256.is_some()
                && job
                    .steps
                    .iter()
                    .any(|step| step.conclusion.as_deref() == Some("cancelled")) =>
        {
            Ok(Some(RunnerFailure::ExecutionTimeout))
        }
        _ => Ok(None),
    }
}

#[derive(Deserialize)]
struct Page<T> {
    total_count: usize,
    #[serde(alias = "jobs", alias = "workflow_runs")]
    rows: Vec<T>,
}

fn all_pages<T: DeserializeOwned>(raw: &[u8]) -> io::Result<Vec<T>> {
    let first = raw.iter().find(|byte| !byte.is_ascii_whitespace());
    let pages: Vec<Page<T>> = if first == Some(&b'[') {
        serde_json::from_slice(raw)?
    } else {
        vec![serde_json::from_slice(raw)?]
    };
    let declared = pages
        .first()
        .ok_or_else(|| invalid("missing GitHub page"))?
        .total_count;
    if pages.iter().any(|page| page.total_count != declared)
        || pages.iter().map(|page| page.rows.len()).sum::<usize>() != declared
    {
        return Err(invalid("GitHub response has missing or inconsistent pages"));
    }
    Ok(pages.into_iter().flat_map(|page| page.rows).collect())
}

#[derive(Serialize)]
pub struct Ledger {
    commit: String,
    tree: String,
    repository: String,
    event: String,
    hosted_jobs_expected: usize,
    runs: Vec<WorkflowRun>,
    attempts: Vec<Job>,
    latest: Vec<Job>,
    unobserved_jobs: Vec<(&'static str, &'static str)>,
    raw_api_sha256: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    runner_diagnostics: Vec<RunnerDiagnostic>,
}

pub fn roster() -> &'static [(&'static str, &'static str)] {
    &EXPECTED_JOBS
}

/// Collect records without choosing a candidate, discarding retry history, or
/// attributing an operator's records to the independent reviewer.
pub fn collect(
    scope: Scope,
    commit_raw: &[u8],
    runs_raw: &[u8],
    mut read_jobs: impl FnMut(u64) -> io::Result<Vec<u8>>,
    mut read_log: impl FnMut(u64) -> io::Result<Option<Vec<u8>>>,
    mut read_annotations: impl FnMut(u64) -> io::Result<Option<Vec<u8>>>,
) -> io::Result<Ledger> {
    let git: GitCommit = serde_json::from_slice(commit_raw)?;
    if !known_id(&scope.commit, 20)
        || !known_id(&scope.tree, 20)
        || !matches!(scope.event.as_str(), "pull_request" | "push")
        || scope.repository.is_empty()
        || git.sha != scope.commit
        || git.tree.sha != scope.tree
    {
        return Err(invalid(
            "GitHub commit or tree differs from the candidate scope",
        ));
    }
    let mut raw_api_sha256 = BTreeMap::from([
        ("github-commit.json".into(), hex(&hash(commit_raw))),
        ("github-runs.json".into(), hex(&hash(runs_raw))),
    ]);
    let mut runs = BTreeMap::new();
    let workflows: BTreeSet<_> = roster().iter().map(|(workflow, _)| *workflow).collect();
    let mut run_ids = BTreeSet::new();
    for run in all_pages::<WorkflowRun>(runs_raw)? {
        if !workflows.contains(run.path.as_str()) {
            continue;
        }
        if run.head_sha != scope.commit
            || run.event != scope.event
            || !run
                .repository
                .full_name
                .eq_ignore_ascii_case(&scope.repository)
            || run.run_attempt == 0
            || run.id == 0
            || !run_ids.insert(run.id)
            || runs.insert(run.path.clone(), run).is_some()
        {
            return Err(invalid("CI workflow run has an invalid or ambiguous scope"));
        }
    }

    let mut attempts = Vec::new();
    let mut slots = BTreeSet::new();
    let mut ids = BTreeSet::new();
    let mut check_runs = BTreeSet::new();
    let mut runner_diagnostics = Vec::new();
    for run in runs.values() {
        let raw = read_jobs(run.id)?;
        raw_api_sha256.insert(format!("jobs/{}.json", run.id), hex(&hash(&raw)));
        for observed in all_pages::<RawJob>(&raw)? {
            let runner = (observed.runner_id.is_some()
                || observed.started_at.is_some()
                || observed.completed_at.is_some())
            .then_some(RunnerEvidence {
                id: observed.runner_id,
                started_at: observed.started_at,
                completed_at: observed.completed_at,
            });
            let mut job = Job {
                id: observed.id,
                run_id: observed.run_id,
                run_attempt: observed.run_attempt,
                event: run.event.clone(),
                name: observed.name,
                head_sha: observed.head_sha,
                workflow: run.path.clone(),
                status: observed.status,
                conclusion: observed.conclusion,
                observations_before_first_step: observed.steps.is_empty(),
                steps: observed.steps,
                checkout_sha: None,
                checkout_tree: None,
                log_sha256: None,
                runner,
            };
            if !checked_attempt(&job, &scope.commit)
                || job.run_id != run.id
                || job.run_attempt > run.run_attempt
                || !ids.insert(job.id)
                || !slots.insert((job.run_id, job.name.clone(), job.run_attempt))
            {
                return Err(invalid(
                    "CI job belongs to another run, attempt or candidate, or is duplicated",
                ));
            }
            if job.status == "completed"
                && !job.steps.is_empty()
                && let Some(raw) = read_log(job.id)?
            {
                job.log_sha256 = Some(hex(&hash(&raw)));
                job.checkout_sha =
                    checkout_in_log(&String::from_utf8_lossy(&raw)).map(str::to_owned);
                if job.checkout_sha.as_deref() == Some(&scope.commit) {
                    job.checkout_tree = Some(scope.tree.clone());
                }
            }
            if let Some(url) = observed.check_run_url {
                let id = check_run_id(&scope.repository, &url)?;
                if !check_runs.insert(id) {
                    return Err(invalid("check run is shared by distinct job records"));
                }
                if job.status == "completed"
                    && job.conclusion.as_deref() != Some("success")
                    && let Some(raw) = read_annotations(id)?
                {
                    let digest = hex(&hash(&raw));
                    raw_api_sha256
                        .insert(format!("check-run-{id}-annotations.json"), digest.clone());
                    if let Some(failure) = runner_failure(&job, &raw)? {
                        runner_diagnostics.push(RunnerDiagnostic {
                            job: job.id,
                            run: job.run_id,
                            attempt: job.run_attempt,
                            check_run: id,
                            annotations_sha256: digest,
                            failure,
                        });
                    }
                }
            }
            attempts.push(job);
        }
    }

    attempts.sort_by(|a, b| {
        (&a.workflow, &a.name, a.run_attempt, a.id).cmp(&(
            &b.workflow,
            &b.name,
            b.run_attempt,
            b.id,
        ))
    });
    let mut latest = Vec::new();
    let mut unobserved_jobs = Vec::new();
    for &(workflow, name) in roster() {
        if let Some(job) = attempts
            .iter()
            .rfind(|job| job.workflow == workflow && job.name == name)
        {
            latest.push(job.clone());
        } else {
            unobserved_jobs.push((workflow, name));
        }
    }
    runner_diagnostics.sort_by_key(|row| (row.run, row.attempt, row.job));
    Ok(Ledger {
        commit: scope.commit,
        tree: scope.tree,
        repository: scope.repository,
        event: scope.event,
        hosted_jobs_expected: roster().len(),
        runs: runs.into_values().collect(),
        attempts,
        latest,
        unobserved_jobs,
        raw_api_sha256,
        runner_diagnostics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn scope() -> Scope {
        Scope {
            repository: "example/kvalah".into(),
            commit: "a".repeat(40),
            tree: "b".repeat(40),
            event: "pull_request".into(),
        }
    }

    fn raw_commit() -> Vec<u8> {
        serde_json::to_vec(&json!({"sha": scope().commit, "tree": {"sha": scope().tree}})).unwrap()
    }

    fn runs() -> Value {
        json!({"total_count": 1, "workflow_runs": [{
            "id": 114,
            "path": ".github/workflows/ci.yml",
            "event": scope().event,
            "head_sha": scope().commit,
            "run_attempt": 2,
            "status": "completed",
            "conclusion": "cancelled",
            "repository": {"full_name": scope().repository},
        }]})
    }

    fn job(id: u64, attempt: u64, name: &str, conclusion: &str, steps: Value) -> Value {
        json!({"id": id, "run_id": 114, "run_attempt": attempt, "name": name,
            "head_sha": scope().commit, "status": "completed", "conclusion": conclusion, "steps": steps })
    }

    fn list() -> Value {
        let step = json!([{"name": "Run actions/checkout@fixture", "status": "completed",
            "conclusion": "success", "number": 1}]);
        json!([{"total_count": 3, "jobs": [
            job(301, 1, "Test (Node 24)", "success", step.clone()),
            job(312, 2, "Test (Node 24)", "cancelled", json!([]))
        ]}, {"total_count": 3, "jobs": [
            job(302, 1, "Test (Node 22)", "success", step)
        ]}])
    }

    fn run(raw_runs: &Value, jobs: &Value) -> io::Result<Ledger> {
        run_with_annotations(raw_runs, jobs, |_| Ok(None))
    }

    fn run_with_annotations(
        raw_runs: &Value,
        jobs: &Value,
        annotations: impl FnMut(u64) -> io::Result<Option<Vec<u8>>>,
    ) -> io::Result<Ledger> {
        collect(
            scope(),
            &raw_commit(),
            &serde_json::to_vec(raw_runs)?,
            |id| {
                assert_eq!(id, 114);
                Ok(serde_json::to_vec(jobs)?)
            },
            |id| {
                let revision = match id {
                    301 => scope().commit,
                    302 => "0".repeat(40),
                    _ => panic!("an unallocated job has no log"),
                };
                Ok(Some(
                    format!("[command] git log -1 --format=%H\n{revision}\n").into_bytes(),
                ))
            },
            annotations,
        )
    }

    #[test]
    fn collects_all_attempts_and_separates_missing_jobs_and_exact_checkouts() -> io::Result<()> {
        let ledger = run(&runs(), &list())?;
        assert_eq!(roster().len(), 19);
        assert_eq!(ledger.attempts.len(), 3);
        assert_eq!(ledger.unobserved_jobs.len(), 17);
        let latest = ledger.latest.iter().find(|job| job.id == 312).unwrap();
        assert_eq!(latest.conclusion.as_deref(), Some("cancelled"));
        assert!(latest.observations_before_first_step);
        assert!(latest.log_sha256.is_none());
        let original = ledger.attempts.iter().find(|job| job.id == 301).unwrap();
        let wrong = ledger.attempts.iter().find(|job| job.id == 302).unwrap();
        assert_eq!(
            original.checkout_tree.as_deref(),
            Some(scope().tree.as_str())
        );
        assert_eq!(wrong.checkout_sha.as_deref(), Some("0".repeat(40).as_str()));
        assert!(wrong.checkout_tree.is_none());
        assert!(ledger.raw_api_sha256.contains_key("jobs/114.json"));
        Ok(())
    }

    #[test]
    fn rejects_missing_pages_repeated_attempts_and_incompatible_scopes() {
        let mut incomplete = list();
        incomplete.as_array_mut().unwrap().pop();
        assert!(run(&runs(), &incomplete).is_err());

        let mut repeated = list();
        repeated[1]["jobs"][0]["name"] = json!("Test (Node 24)");
        assert!(run(&runs(), &repeated).is_err());

        let mut wrong_head = list();
        wrong_head[1]["jobs"][0]["head_sha"] = json!("8".repeat(40));
        assert!(run(&runs(), &wrong_head).is_err());

        let mut other_repository = runs();
        other_repository["workflow_runs"][0]["repository"]["full_name"] = json!("other/kvalah");
        assert!(run(&other_repository, &list()).is_err());

        let mut wrong_tree = scope();
        wrong_tree.tree = "3".repeat(40);
        assert!(
            collect(
                wrong_tree,
                &raw_commit(),
                b"{}",
                |_| unreachable!(),
                |_| unreachable!(),
                |_| unreachable!()
            )
            .is_err()
        );
    }

    #[test]
    fn retains_runner_assignment_without_treating_queue_time_as_execution() -> io::Result<()> {
        let mut jobs = list();
        jobs[0]["jobs"][0]["runner_id"] = json!(203);
        jobs[0]["jobs"][0]["started_at"] = json!("2026-12-23T17:34:17Z");
        jobs[0]["jobs"][1]["runner_id"] = json!(0);
        jobs[0]["jobs"][1]["started_at"] = json!("2026-12-23T17:19:13Z");
        jobs[0]["jobs"][1]["completed_at"] = json!("2026-12-23T17:34:15Z");
        let ledger = run(&runs(), &jobs)?;
        let find = |id| ledger.attempts.iter().find(|job| job.id == id).unwrap();
        let assigned = find(301);
        assert!(assigned.runner.as_ref().unwrap().assigned());
        let cancelled = find(312);
        let runner = cancelled.runner.as_ref().unwrap();
        assert_eq!(
            runner.phase(&cancelled.status, cancelled.steps.len()),
            "completed_unassigned"
        );
        assert_eq!(runner.phase("pending", 0), "pending");
        assert_eq!(runner.phase("queued", 0), "queued");
        assert_eq!(
            runner.phase("completed", 1),
            "runner_unconfirmed_after_steps"
        );
        assert!(!runner.assigned());
        assert_eq!(runner.completed_at.as_deref(), Some("2026-12-23T17:34:15Z"));
        assert!(find(302).runner.is_none());
        Ok(())
    }

    #[test]
    fn ties_failure_diagnostics_to_the_check_run_and_actual_runner_state() -> io::Result<()> {
        let mut jobs = list();
        let first = &mut jobs[0]["jobs"][0];
        first["runner_id"] = json!(203);
        first["started_at"] = json!("2026-12-23T17:34:17Z");
        first["completed_at"] = json!("2026-12-23T18:34:17Z");
        first["conclusion"] = json!("cancelled");
        first["steps"][0]["conclusion"] = json!("cancelled");
        first["check_run_url"] =
            json!("https://api.github.com/repos/example/kvalah/check-runs/501");
        let second = &mut jobs[0]["jobs"][1];
        second["runner_id"] = json!(0);
        second["started_at"] = json!("2026-12-23T17:19:13Z");
        second["completed_at"] = json!("2026-12-23T17:34:15Z");
        second["check_run_url"] =
            json!("https://api.github.com/repos/example/kvalah/check-runs/512");
        let timeout = "The job has exceeded the maximum execution time of 1h0m0s";
        let before_acquire =
            "The job was not acquired by Runner of type hosted even after multiple attempts";
        let notice = "Due to capacity constraints, jobs targeting macOS arm64 runners may experience longer queue times.";
        let message = |level, message| json!({"annotation_level": level, "message": message});
        let timeout_rows =
            serde_json::to_vec(&[message("failure", timeout), message("notice", notice)])?;
        let queue_rows = serde_json::to_vec(&[message("failure", before_acquire)])?;
        let audit = run_with_annotations(&runs(), &jobs, |id| {
            Ok(Some(match id {
                501 => timeout_rows.clone(),
                512 => queue_rows.clone(),
                _ => unreachable!(),
            }))
        })?;
        assert_eq!(audit.runner_diagnostics.len(), 2);
        let execution = &audit.runner_diagnostics[0];
        assert_eq!((execution.job, execution.check_run), (301, 501));
        assert!(matches!(execution.failure, RunnerFailure::ExecutionTimeout));
        assert_eq!(execution.annotations_sha256, hex(&hash(&timeout_rows)));
        let queue = &audit.runner_diagnostics[1];
        assert_eq!((queue.job, queue.check_run), (312, 512));
        assert!(matches!(queue.failure, RunnerFailure::NotAcquired));
        assert_eq!(
            audit.raw_api_sha256["check-run-512-annotations.json"],
            hex(&hash(&queue_rows))
        );

        let paged = serde_json::to_vec(&json!([
            [message("notice", notice)],
            [message("failure", before_acquire)]
        ]))?;
        let audit =
            run_with_annotations(&runs(), &jobs, |id| Ok((id == 512).then(|| paged.clone())))?;
        let [queue] = audit.runner_diagnostics.as_slice() else {
            panic!("expected one diagnosis from the original GitHub pages");
        };
        assert!(matches!(queue.failure, RunnerFailure::NotAcquired));
        assert_eq!(queue.annotations_sha256, hex(&hash(&paged)));

        let exchanged = run_with_annotations(&runs(), &jobs, |id| {
            Ok(Some(if id == 501 {
                queue_rows.clone()
            } else {
                timeout_rows.clone()
            }))
        })?;
        assert!(exchanged.runner_diagnostics.is_empty());
        let contradictory = serde_json::to_vec(&[
            message("failure", timeout),
            message("failure", before_acquire),
        ])?;
        for unconfirmed in [
            contradictory,
            serde_json::to_vec(&[message("notice", notice)])?,
        ] {
            let audit = run_with_annotations(&runs(), &jobs, |_| Ok(Some(unconfirmed.clone())))?;
            assert!(audit.runner_diagnostics.is_empty());
        }
        assert!(run_with_annotations(&runs(), &jobs, |_| Ok(Some(b"null".to_vec()))).is_err());
        assert!(run(&runs(), &jobs)?.runner_diagnostics.is_empty());

        let mut reused = jobs.clone();
        reused[0]["jobs"][1]["check_run_url"] = reused[0]["jobs"][0]["check_run_url"].clone();
        assert!(run(&runs(), &reused).is_err());
        jobs[0]["jobs"][1]["check_run_url"] =
            json!("https://api.github.com/repos/other/kvalah/check-runs/512");
        assert!(run(&runs(), &jobs).is_err());
        Ok(())
    }
}
