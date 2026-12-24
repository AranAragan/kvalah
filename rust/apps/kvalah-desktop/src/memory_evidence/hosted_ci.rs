//! Entry points for the operator's offline Hosted CI collection.
use super::{DOCUMENT_LIMIT, hosted_artifact_inventory, hosted_log, read_member, write_member};
use kvalah_memory_lab::ci_evidence::{self, collection, sources};
use kvalah_storage::Directory;
use std::{ffi::OsString, io, path::Path};

pub(crate) fn roster_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    if args.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the Hosted CI roster takes no arguments",
        ));
    }
    let names: Vec<_> = collection::roster()
        .iter()
        .map(|(workflow, name)| format!("{workflow}/{name}"))
        .collect();
    serde_json::to_writer_pretty(io::stdout().lock(), &names)?;
    println!();
    Ok(())
}

pub(crate) fn workflow_sources_cli(
    capture: bool,
    mut args: impl Iterator<Item = OsString>,
) -> io::Result<()> {
    let (Some(path), Some(commit), Some(tree)) = (args.next(), args.next(), args.next()) else {
        return Err(io::Error::other(
            "expected repository or workflow proof, exact commit and tree",
        ));
    };
    let commit = commit
        .to_str()
        .ok_or_else(|| io::Error::other("invalid Git commit"))?;
    let tree = tree
        .to_str()
        .ok_or_else(|| io::Error::other("invalid Git tree"))?;
    let path = Path::new(&path);
    let output = args.next();
    if args.next().is_some() || capture != output.is_some() {
        return Err(io::Error::other(
            "workflow capture requires a new output file",
        ));
    }
    let raw = if capture {
        super::require_kvalah_origin(path)?;
        let snapshot = sources::capture(commit, tree, |kind, object| {
            super::offline_git(path, &["cat-file", kind, object])
        })?;
        serde_json::to_vec(&snapshot)?
    } else {
        read_member(path, DOCUMENT_LIMIT)?
    };
    let review = sources::review(&raw, commit, tree)?;
    if let Some(output) = output {
        write_member(Path::new(&output), &raw)?;
    }
    serde_json::to_writer(
        io::stdout().lock(),
        &serde_json::json!({
            "commit":commit,"tree":tree,
            "workflow_sources_sha256":kvalah_protocol::hash::sha256(&raw),
            "review":review,
        }),
    )?;
    println!();
    Ok(())
}

pub(crate) fn collect_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(scope), Some(source), Some(output)) = (args.next(), args.next(), args.next()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected candidate scope, raw GitHub evidence directory and new CI ledger path",
        ));
    };
    if args.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unexpected Hosted CI collection argument",
        ));
    }
    let scope = serde_json::from_slice(&read_member(Path::new(&scope), 16 * 1024)?)?;
    let source = Directory::open(Path::new(&source)).map_err(io::Error::other)?;
    let jobs = source.child("jobs", false).map_err(io::Error::other)?;
    let logs = source.child("logs", false).map_err(io::Error::other)?;
    let required = |dir: &Directory, name: &str| {
        dir.read(name, DOCUMENT_LIMIT)
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("missing Hosted CI primary file ({name})"),
                )
            })
    };
    let commit = required(&source, "github-commit.json")?;
    let runs = required(&source, "github-runs.json")?;
    let ledger = collection::collect(
        scope,
        &commit,
        &runs,
        |id| required(&jobs, &format!("{id}.json")),
        |id| {
            logs.read(&format!("{id}.log"), 64 * 1024 * 1024)
                .map_err(io::Error::other)
        },
        |id| {
            source
                .read(&format!("check-run-{id}-annotations.json"), DOCUMENT_LIMIT)
                .map_err(io::Error::other)
        },
    )?;
    let bytes = serde_json::to_vec_pretty(&ledger)?;
    write_member(Path::new(&output), &bytes)?;
    let digest = kvalah_protocol::hash::sha256(&bytes);
    serde_json::to_writer(
        io::stdout().lock(),
        &serde_json::json!({ "ledger_sha256": digest.to_string() }),
    )?;
    println!();
    Ok(())
}

pub(crate) fn stage_input(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let [Some(evidence), Some(scope), Some(anchors), None] =
        [args.next(), args.next(), args.next(), args.next()]
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected CI evidence directory, candidate scope and independently pinned CI anchors",
        ));
    };
    let scope = serde_json::from_slice(&read_member(Path::new(&scope), 16 * 1024)?)?;
    let anchors: ci_evidence::Anchors =
        serde_json::from_slice(&read_member(Path::new(&anchors), 16 * 1024)?)?;
    if anchors.artifact_inventories.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "independent CI artifact inventory pins missing",
        ));
    }
    let evidence = Directory::open(Path::new(&evidence)).map_err(io::Error::other)?;
    let read = |name| {
        evidence
            .read(name, DOCUMENT_LIMIT)
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("missing CI primary file ({name})"),
                )
            })
    };
    let ledger = read("ci-ledger.json")?;
    let checkouts = read("ci-checkouts.json")?;
    let logs = evidence.child("ci-logs", false).map_err(io::Error::other)?;
    let artifacts = evidence
        .child("ci-artifacts", false)
        .map_err(io::Error::other)?;
    let workflow_sources = evidence
        .read(sources::MEMBER, DOCUMENT_LIMIT)
        .map_err(io::Error::other)?;
    let document = ci_evidence::stage_document(
        &ledger,
        &checkouts,
        &anchors,
        &scope,
        workflow_sources.as_deref(),
        |job| hosted_log(&logs, job),
        |run| hosted_artifact_inventory(&artifacts, run),
    )?;
    let bytes = serde_json::to_vec_pretty(&document)?;
    evidence
        .create("ci.json", &bytes)
        .map_err(io::Error::other)?;
    serde_json::to_writer(
        io::stdout().lock(),
        &serde_json::json!({
            "ci_sha256": kvalah_protocol::hash::sha256(&bytes).to_string(),
            "exact_jobs": collection::roster().len(),
        }),
    )?;
    println!();
    Ok(())
}
