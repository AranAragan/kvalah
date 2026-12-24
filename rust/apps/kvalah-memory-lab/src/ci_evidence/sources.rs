//! Exact workflow bytes rooted in the already selected Git commit and tree.
use super::{LEGACY_JOB_DRAIN_COMMAND, RUST_JOB_DRAIN_COMMAND, invalid};
use crate::{ci_topology, git_ancestry, hash, hex};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io};

pub const MEMBER: &str = "ci-workflows.json";
const MAX_TREE_BYTES: usize = 768 * 1024;
const FILES: [&str; 4] = [
    "ci.yml",
    "offload-native.yml",
    "rust01.yml",
    "workspace-cutover.yml",
];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    schema: u8,
    commit: String,
    root: String,
    github: String,
    workflows: String,
    #[serde(deserialize_with = "unique_files")]
    files: BTreeMap<String, String>,
}

fn unique_files<'de, D>(decoder: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Match a fixed roster and reject a file declared twice, even when the bytes match.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Files {
        #[serde(rename = "ci.yml")]
        ci: String,
        #[serde(rename = "offload-native.yml")]
        offload: String,
        #[serde(rename = "rust01.yml")]
        native: String,
        #[serde(rename = "workspace-cutover.yml")]
        workspace: String,
    }
    let files = Files::deserialize(decoder)?;
    Ok(FILES
        .into_iter()
        .map(str::to_owned)
        .zip([files.ci, files.offload, files.native, files.workspace])
        .collect())
}

#[derive(Serialize)]
pub struct WorkflowSource {
    pub object: String,
    pub sha256: String,
}

#[derive(Serialize)]
pub struct Review {
    pub files: BTreeMap<String, WorkflowSource>,
    pub rust_shard: bool,
    #[serde(skip)]
    pub(super) rust_job_drain: bool,
}

fn decode(encoded: &str, limit: usize) -> io::Result<Vec<u8>> {
    if encoded.len() > limit.div_ceil(3) * 4 {
        return Err(invalid("CI Git object encoding exceeds its bound"));
    }
    let bytes = STANDARD.decode(encoded).map_err(io::Error::other)?;
    if bytes.len() > limit || STANDARD.encode(&bytes) != encoded {
        return Err(invalid("CI Git object has invalid bytes or encoding"));
    }
    Ok(bytes)
}

fn tree_entry(tree: &[u8], expected: &str, name: &str, mode: &str) -> io::Result<String> {
    if tree.len() > MAX_TREE_BYTES || git_ancestry::object_id("tree", tree) != expected {
        return Err(invalid("CI source tree differs from its parent object"));
    }
    let mut rest = tree;
    let mut result = None;
    while !rest.is_empty() {
        let end = rest
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(|| invalid("unterminated CI Git tree entry"))?;
        let entry = &rest[..end];
        let (object, tail) = rest[end + 1..]
            .split_at_checked(20)
            .ok_or_else(|| invalid("truncated CI Git tree entry"))?;
        rest = tail;
        let separator = entry
            .iter()
            .position(|byte| *byte == b' ')
            .ok_or_else(|| invalid("malformed CI Git tree entry"))?;
        if &entry[separator + 1..] == name.as_bytes()
            && (&entry[..separator] != mode.as_bytes() || result.replace(hex(object)).is_some())
        {
            return Err(invalid(format!(
                "CI Git path is ambiguous or has the wrong object type ({name})"
            )));
        }
    }
    result.ok_or_else(|| invalid(format!("CI Git path missing ({name})")))
}

pub fn capture(
    candidate: &str,
    tree: &str,
    mut read: impl FnMut(&str, &str) -> io::Result<Vec<u8>>,
) -> io::Result<Snapshot> {
    if !(git_ancestry::is_oid(candidate) && git_ancestry::is_oid(tree)) {
        return Err(invalid("CI sources require an exact Git commit and tree"));
    }
    let commit = read("commit", candidate)?;
    let subject = git_ancestry::commit(&commit)?;
    if subject.id != candidate || subject.tree != tree {
        return Err(invalid("CI source commit differs from the candidate"));
    }
    let root = read("tree", tree)?;
    let github_id = tree_entry(&root, tree, ".github", "40000")?;
    let github = read("tree", &github_id)?;
    let workflows_id = tree_entry(&github, &github_id, "workflows", "40000")?;
    let workflows = read("tree", &workflows_id)?;
    let mut files = BTreeMap::new();
    for name in FILES {
        let id = tree_entry(&workflows, &workflows_id, name, "100644")?;
        let bytes = read("blob", &id)?;
        if bytes.len() > git_ancestry::MAX_OBJECT_BYTES
            || git_ancestry::object_id("blob", &bytes) != id
        {
            return Err(invalid(format!(
                "CI workflow blob differs from the candidate ({name})"
            )));
        }
        files.insert(name.to_owned(), STANDARD.encode(bytes));
    }
    Ok(Snapshot {
        schema: 1,
        commit: STANDARD.encode(commit),
        root: STANDARD.encode(root),
        github: STANDARD.encode(github),
        workflows: STANDARD.encode(workflows),
        files,
    })
}

pub fn review(raw: &[u8], candidate: &str, tree: &str) -> io::Result<Review> {
    let snapshot: Snapshot = serde_json::from_slice(raw)?;
    let commit = decode(&snapshot.commit, git_ancestry::MAX_OBJECT_BYTES)?;
    let subject = git_ancestry::commit(&commit)?;
    if snapshot.schema != 1 || subject.id != candidate || subject.tree != tree {
        return Err(invalid(
            "CI source snapshot belongs to another commit or tree",
        ));
    }
    let root = decode(&snapshot.root, MAX_TREE_BYTES)?;
    let github = decode(&snapshot.github, MAX_TREE_BYTES)?;
    let workflows = decode(&snapshot.workflows, MAX_TREE_BYTES)?;
    let github_id = tree_entry(&root, tree, ".github", "40000")?;
    let workflows_id = tree_entry(&github, &github_id, "workflows", "40000")?;
    let mut files = BTreeMap::new();
    let mut sources = BTreeMap::new();
    for (name, encoded) in &snapshot.files {
        let bytes = decode(encoded, git_ancestry::MAX_OBJECT_BYTES)?;
        let object = tree_entry(&workflows, &workflows_id, name, "100644")?;
        if git_ancestry::object_id("blob", &bytes) != object {
            return Err(invalid(format!("CI source content was replaced ({name})")));
        }
        let path = format!(".github/workflows/{name}");
        files.insert(
            path.clone(),
            WorkflowSource {
                object,
                sha256: hex(&hash(&bytes)),
            },
        );
        sources.insert(path, String::from_utf8(bytes).map_err(io::Error::other)?);
    }
    let ci = &sources[".github/workflows/ci.yml"];
    let rust_shard = ci
        .lines()
        .any(|line| line.contains("queued-rust-fusion-shard"));
    let rust_job_drain = job_drain_rule(&sources[".github/workflows/rust01.yml"], rust_shard)?;
    if rust_shard {
        for (path, source) in sources {
            ci_topology::verify_workflow(
                &path,
                &source,
                ci_topology::QueuePolicy::QueuedRustFusionShard,
            )
            .map_err(|error| invalid(format!("{path}: {error}")))?;
        }
    }
    Ok(Review {
        files,
        rust_shard,
        rust_job_drain,
    })
}

fn job_drain_rule(workflow: &str, required: bool) -> io::Result<bool> {
    let count = |command| {
        workflow
            .lines()
            .filter(|line| line.trim() == command)
            .count()
    };
    match (
        count(LEGACY_JOB_DRAIN_COMMAND),
        count(RUST_JOB_DRAIN_COMMAND),
    ) {
        (0, 1) => Ok(true),
        (1, 0) => Ok(false),
        (0, 0) if !required => Ok(false),
        _ => Err(invalid(
            "CI Windows Job drain must use one registered check",
        )),
    }
}

#[cfg(test)]
pub(super) fn fixture() -> io::Result<(Vec<u8>, String, String)> {
    fn entry(mode: &str, name: &str, sha: &str) -> Vec<u8> {
        let mut raw = format!("{mode} {name}\0").into_bytes();
        for offset in (0..sha.len()).step_by(2) {
            raw.push(u8::from_str_radix(&sha[offset..offset + 2], 16).unwrap());
        }
        raw
    }
    let mut objects = BTreeMap::new();
    let mut store = |kind: &str, bytes: Vec<u8>| {
        let sha = git_ancestry::object_id(kind, &bytes);
        objects.insert((kind.to_owned(), sha.clone()), bytes);
        sha
    };
    let mut workflows = Vec::new();
    for (file, bytes) in FILES.into_iter().zip([
        include_bytes!("../../../../../.github/workflows/ci.yml").as_slice(),
        include_bytes!("../../../../../.github/workflows/offload-native.yml").as_slice(),
        include_bytes!("../../../../../.github/workflows/rust01.yml").as_slice(),
        include_bytes!("../../../../../.github/workflows/workspace-cutover.yml").as_slice(),
    ]) {
        let blob = store("blob", bytes.to_vec());
        workflows.extend(entry("100644", file, &blob));
    }
    let workflows = store("tree", workflows);
    let github = store("tree", entry("40000", "workflows", &workflows));
    let tree = store("tree", entry("40000", ".github", &github));
    let commit = store(
        "commit",
        format!("tree {tree}\nauthor fixture <fixture@example.test> 0 +0000\n\nfixture\n")
            .into_bytes(),
    );
    let snapshot = capture(&commit, &tree, |kind, sha| {
        objects
            .remove(&(kind.to_owned(), sha.to_owned()))
            .ok_or_else(|| invalid("test Git object not found"))
    })?;
    Ok((serde_json::to_vec(&snapshot)?, commit, tree))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_drain_rule_matches_native_and_preserves_historical_checkout() -> io::Result<()> {
        assert!(job_drain_rule(RUST_JOB_DRAIN_COMMAND, true)?);
        assert!(!job_drain_rule(LEGACY_JOB_DRAIN_COMMAND, true)?);
        assert!(!job_drain_rule("", false)?);
        let both = format!("{RUST_JOB_DRAIN_COMMAND}\n{LEGACY_JOB_DRAIN_COMMAND}");
        assert!(job_drain_rule(&both, true).is_err());
        assert!(job_drain_rule("", true).is_err());
        Ok(())
    }

    #[test]
    fn workflow_proof_rejects_replaced_blobs_trees_and_file_inventory() -> io::Result<()> {
        let (raw, commit, tree) = fixture()?;
        let accepted = review(&raw, &commit, &tree)?;
        assert!(accepted.rust_shard);
        assert!(accepted.rust_job_drain);
        assert_eq!(accepted.files.len(), FILES.len());
        assert!(review(&raw, &"a".repeat(40), &tree).is_err());
        assert!(review(&raw, &commit, &"a".repeat(40)).is_err());
        let mut proof: serde_json::Value = serde_json::from_slice(&raw)?;
        let files = proof["files"].as_object_mut().unwrap();
        let original = files.remove("ci.yml").unwrap();
        assert!(review(&serde_json::to_vec(&proof)?, &commit, &tree).is_err());
        proof["files"]["ci.yml"] = serde_json::json!(STANDARD.encode("jobs: {}"));
        assert!(review(&serde_json::to_vec(&proof)?, &commit, &tree).is_err());
        proof["files"]["ci.yml"] = original;
        proof["workflows"] = proof["github"].clone();
        assert!(review(&serde_json::to_vec(&proof)?, &commit, &tree).is_err());
        let repeated = String::from_utf8(raw).map_err(io::Error::other)?.replacen(
            "\"ci.yml\":",
            "\"ci.yml\":\"\",\"ci.yml\":",
            1,
        );
        assert!(review(repeated.as_bytes(), &commit, &tree).is_err());
        Ok(())
    }
}
