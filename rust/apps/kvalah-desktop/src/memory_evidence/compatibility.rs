//! Offline Git provenance and replay of the closed compatibility fixture.

use super::{DOCUMENT_LIMIT, Scope, read_member, sha256, write_member};
use base64::{Engine, engine::general_purpose::STANDARD};
use kvalah_memory_lab::git_ancestry::{self, MAX_COMMITS, MEMBER, MT_BASE, NATIVE_BASE, Snapshot};
use kvalah_memory_lab::{FRAGMENT_BYTES, verify_fragment_fixture};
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

const FRAGMENT: &str = "compatibility-fragment.fp16";
const REPLAY: &str = "compatibility-fixture.json";

pub(crate) fn primary_fixture(
    evidence: &Directory,
    document: Option<&[u8]>,
    independent_pin: Option<&str>,
) -> io::Result<()> {
    let missing = |reason| io::Error::new(io::ErrorKind::NotFound, reason);
    let pin =
        independent_pin.ok_or_else(|| missing("independent closed compatibility pin missing"))?;
    let document: Value =
        serde_json::from_slice(document.ok_or_else(|| missing("compatibility document missing"))?)?;
    let fixture = &document["fixture"];
    let replay_pin = fixture["replay_sha256"]
        .as_str()
        .ok_or_else(|| missing("compatibility document has no closed replay digest"))?;
    if fixture["fragment_sha256"] != pin {
        return Err(io::Error::other(
            "compatibility document refers to another closed fragment",
        ));
    }
    let raw = evidence
        .read(FRAGMENT, FRAGMENT_BYTES as u64)
        .map_err(io::Error::other)?
        .ok_or_else(|| missing("primary closed compatibility fragment missing"))?;
    if sha256(&raw).to_string() != pin {
        return Err(io::Error::other(
            "closed compatibility fragment differs from its independent pin",
        ));
    }
    let report = evidence
        .read(REPLAY, 4096)
        .map_err(io::Error::other)?
        .ok_or_else(|| missing("primary closed compatibility replay report missing"))?;
    if sha256(&report).to_string() != replay_pin {
        return Err(io::Error::other(
            "closed compatibility replay differs from the indexed digest",
        ));
    }
    let claimed: Value = serde_json::from_slice(&report)?;
    let scratch = tempfile::Builder::new()
        .prefix("kvalah-fixture-replay-")
        .tempdir()?;
    let observed = verify_fragment_fixture(&raw, pin, &scratch.path().join("cache"))?;
    if observed != claimed {
        return Err(io::Error::other(
            "closed compatibility replay disagrees with the recorded operations",
        ));
    }
    scratch.close()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fixture_requires_original_bytes_independent_pin_and_replayed_result() -> io::Result<()> {
        let sandbox = tempfile::tempdir()?;
        let evidence = Directory::open(sandbox.path()).map_err(io::Error::other)?;
        let raw = [0; FRAGMENT_BYTES];
        let pin = sha256(&raw).to_string();
        let mut recorded =
            verify_fragment_fixture(&raw, &pin, &sandbox.path().join("capture-cache"))?;
        let report = serde_json::to_vec(&recorded)?;
        let document = |output: &[u8]| {
            serde_json::to_vec(&json!({"fixture":{
                "fragment_sha256":pin, "replay_sha256":sha256(output).to_string(),
            }}))
        };
        let accepted = document(&report)?;
        assert!(primary_fixture(&evidence, Some(&accepted), None).is_err());
        assert!(primary_fixture(&evidence, Some(&accepted), Some(&pin)).is_err());
        evidence.create(FRAGMENT, &raw).map_err(io::Error::other)?;
        evidence.create(REPLAY, &report).map_err(io::Error::other)?;
        primary_fixture(&evidence, Some(&accepted), Some(&pin))?;

        let mut other_fragment = raw;
        other_fragment[0] ^= 1;
        evidence
            .replace(FRAGMENT, &other_fragment)
            .map_err(io::Error::other)?;
        assert!(primary_fixture(&evidence, Some(&accepted), Some(&pin)).is_err());
        evidence.replace(FRAGMENT, &raw).map_err(io::Error::other)?;

        recorded["retries_created_new_entries"] = json!(1);
        let wrong_result = serde_json::to_vec(&recorded)?;
        evidence
            .replace(REPLAY, &wrong_result)
            .map_err(io::Error::other)?;
        assert!(primary_fixture(&evidence, Some(&accepted), Some(&pin)).is_err());
        assert!(primary_fixture(&evidence, Some(&document(&wrong_result)?), Some(&pin)).is_err());
        assert!(primary_fixture(&evidence, Some(&accepted), Some(&"b".repeat(64))).is_err());
        Ok(())
    }
}
