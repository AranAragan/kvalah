//! Join completed upload receipts to an independently recorded GitHub API inventory.
use super::{Audit, LogChecks, invalid};
use crate::{hash, parse_id};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

pub(super) const REPOSITORY: u64 = 1_468_539_092;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunPin {
    pub run: u64,
    pub sha256: String,
}

#[derive(Deserialize)]
struct Page {
    total_count: usize,
    artifacts: Vec<Artifact>,
}

#[derive(Deserialize)]
struct Artifact {
    id: u64,
    name: String,
    digest: Option<String>,
    size_in_bytes: u64,
    workflow_run: Origin,
}

#[derive(Deserialize)]
struct Origin {
    id: u64,
    head_sha: String,
    repository_id: u64,
    head_repository_id: u64,
}

#[derive(Debug, Serialize)]
struct Upload {
    id: u64,
    name: String,
    sha256: String,
    size_in_bytes: u64,
    run: u64,
    job: u64,
    attempt: u64,
}

#[derive(Debug, Serialize)]
pub struct Verification {
    pub uploads_verified: usize,
    pub other_artifacts: usize,
    uploads: Vec<Upload>,
}

fn inventory(raw: &[u8]) -> io::Result<Vec<Artifact>> {
    let pages: Vec<Page> = if raw.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'[') {
        serde_json::from_slice(raw)?
    } else {
        vec![serde_json::from_slice(raw)?]
    };
    let total = pages
        .first()
        .ok_or_else(|| invalid("CI artifact inventory is empty"))?
        .total_count;
    if pages.iter().any(|page| page.total_count != total)
        || pages.iter().map(|page| page.artifacts.len()).sum::<usize>() != total
    {
        return Err(invalid(
            "CI artifact inventory has missing or inconsistent pages",
        ));
    }
    Ok(pages.into_iter().flat_map(|page| page.artifacts).collect())
}

pub fn verify(
    audit: &Audit,
    logs: &LogChecks,
    pins: &[RunPin],
    mut read_run: impl FnMut(u64) -> io::Result<Vec<u8>>,
) -> io::Result<Verification> {
    let runs: BTreeSet<_> = audit.jobs.iter().map(|job| job.run).collect();
    let pinned: BTreeMap<_, _> = pins.iter().map(|pin| (pin.run, &pin.sha256)).collect();
    if runs.is_empty() || pinned.len() != pins.len() || !pinned.keys().copied().eq(runs) {
        return Err(invalid(
            "CI artifact inventory must cover each exact workflow run once",
        ));
    }
    let mut artifacts = BTreeMap::new();
    for (run, digest) in pinned {
        let raw = read_run(run)?;
        if hash(&raw) != parse_id(digest)? {
            return Err(invalid(format!(
                "CI artifact inventory digest differs for run {run}"
            )));
        }
        for item in inventory(&raw)? {
            if item.id == 0
                || item.size_in_bytes == 0
                || item.name.is_empty()
                || item.workflow_run.id != run
                || item.workflow_run.head_sha != audit.commit
                || item.workflow_run.repository_id != REPOSITORY
                || item.workflow_run.head_repository_id != REPOSITORY
                || artifacts.insert(item.id, item).is_some()
            {
                return Err(invalid(format!(
                    "CI artifact identity or origin differs for run {run}"
                )));
            }
        }
    }
    let mut uploads = Vec::new();
    for job in &audit.jobs {
        let Some(receipts) = logs.uploads_by_job.get(&job.id) else {
            continue;
        };
        for receipt in receipts {
            let item = artifacts.remove(&receipt.id).ok_or_else(|| {
                invalid(format!(
                    "CI artifact {} from job {} is missing in the GitHub inventory",
                    receipt.id, job.id
                ))
            })?;
            let digest = item
                .digest
                .as_deref()
                .and_then(|value| value.strip_prefix("sha256:"));
            if item.workflow_run.id != job.run
                || item.name != receipt.name
                || digest != Some(receipt.sha256.as_str())
            {
                return Err(invalid(format!(
                    "CI artifact {} name, run or digest disagrees with the receipt from job {}",
                    receipt.id, job.id
                )));
            }
            uploads.push(Upload {
                id: receipt.id,
                sha256: receipt.sha256.clone(),
                name: item.name,
                size_in_bytes: item.size_in_bytes,
                run: job.run,
                job: job.id,
                attempt: job.attempt,
            });
        }
    }
    Ok(Verification {
        uploads_verified: uploads.len(),
        other_artifacts: artifacts.len(),
        uploads,
    })
}
