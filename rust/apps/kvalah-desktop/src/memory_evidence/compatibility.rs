//! Offline Git provenance for the two registered compatibility baselines.

use super::{DOCUMENT_LIMIT, Scope, read_member, sha256, write_member};
use base64::{Engine, engine::general_purpose::STANDARD};
use kvalah_memory_lab::git_ancestry::{self, MAX_COMMITS, MEMBER, MT_BASE, NATIVE_BASE, Snapshot};
use kvalah_storage::Directory;
use serde_json::Value;
use std::{collections::BTreeSet, ffi::OsString, io, path::Path};

fn chain(repository: &Path, head: &str, base: &str) -> io::Result<Vec<String>> {
    let range = format!("{base}..{head}");
    let limit = format!("--max-count={MAX_COMMITS}");
    let raw = super::offline_git(repository, &["rev-list", "--ancestry-path", &limit, &range])?;
    let text = std::str::from_utf8(&raw).map_err(io::Error::other)?;
    let ancestry = text.lines().collect::<BTreeSet<_>>();
    if ancestry.len() >= MAX_COMMITS || ancestry.iter().any(|id| !git_ancestry::is_oid(id)) {
        return Err(io::Error::other(
            "Git ancestry is malformed or exceeds the capture limit",
        ));
    }
    let mut snapshot = Vec::new();
    let mut next = head.to_owned();
    for _ in 0..MAX_COMMITS {
        let raw = super::offline_git(repository, &["cat-file", "commit", &next])?;
        let commit = git_ancestry::commit(&raw)?;
        if commit.id != next {
            return Err(io::Error::other("Git returned a different commit object"));
        }
        snapshot.push(STANDARD.encode(&raw));
        if next == base {
            return Ok(snapshot);
        }
        next = commit
            .parents
            .into_iter()
            .find(|parent| *parent == base || ancestry.contains(parent))
            .ok_or_else(|| io::Error::other("no recorded parent leads to the registered baseline"))?
            .to_owned();
    }
    Err(io::Error::other(
        "registered baseline is outside the Git capture limit",
    ))
}

fn pair(commit: OsString, tree: OsString) -> io::Result<(String, String)> {
    let git_id = |value: OsString| {
        value
            .into_string()
            .ok()
            .filter(|hex| git_ancestry::is_oid(hex))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "expected exact Git object ID")
            })
    };
    Ok((git_id(commit)?, git_id(tree)?))
}

pub(crate) fn capture_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let [
        Some(repository),
        Some(commit),
        Some(tree),
        Some(output),
        None,
    ] = [
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
    ]
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected repository, revision, tree and new ancestry file",
        ));
    };
    let (commit, tree) = pair(commit, tree)?;
    let repository = Path::new(&repository);
    super::require_kvalah_origin(repository)?;
    let snapshot = Snapshot {
        schema: 1,
        mt: chain(repository, &commit, MT_BASE.0)?,
        native_engine: chain(repository, &commit, NATIVE_BASE.0)?,
    };
    let raw = serde_json::to_vec(&snapshot)?;
    if raw.len() as u64 > DOCUMENT_LIMIT {
        return Err(io::Error::other(
            "compatibility Git ancestry exceeds the review limit",
        ));
    }
    git_ancestry::verify(&raw, (&commit, &tree))?;
    write_member(Path::new(&output), &raw)
}

pub(crate) fn verify_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let [Some(input), Some(commit), Some(tree), None] =
        [args.next(), args.next(), args.next(), args.next()]
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected ancestry file, revision and tree",
        ));
    };
    let (commit, tree) = pair(commit, tree)?;
    let raw = read_member(Path::new(&input), DOCUMENT_LIMIT)?;
    git_ancestry::verify(&raw, (&commit, &tree))?;
    serde_json::to_writer(
        io::stdout().lock(),
        &serde_json::json!({
            "schema": 1, "commit": commit, "tree": tree,
            "mt_baseline": MT_BASE.0, "native_engine_baseline": NATIVE_BASE.0,
            "ancestry_sha256": sha256(&raw).to_string()
        }),
    )?;
    println!();
    Ok(())
}

pub(crate) fn primary(
    evidence: &Directory,
    document: Option<&[u8]>,
    scope: &Scope,
) -> io::Result<()> {
    let missing = |name| io::Error::new(io::ErrorKind::NotFound, name);
    let document: Value =
        serde_json::from_slice(document.ok_or_else(|| missing("compatibility document missing"))?)?;
    let pin = document["ancestry_sha256"]
        .as_str()
        .ok_or_else(|| missing("compatibility document has no Git ancestry digest"))?;
    let raw = evidence
        .read(MEMBER, DOCUMENT_LIMIT)
        .map_err(io::Error::other)?
        .ok_or_else(|| missing("primary compatibility Git ancestry file missing"))?;
    if sha256(&raw).to_string() != pin {
        return Err(io::Error::other(
            "compatibility Git ancestry differs from the reviewed digest",
        ));
    }
    git_ancestry::verify(&raw, (&scope.commit, &scope.tree))
}
