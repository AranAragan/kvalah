//! Entry points for the operator's offline Hosted CI collection.
use super::{DOCUMENT_LIMIT, read_member};
use kvalah_memory_lab::ci_evidence::collection;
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
    )?;
    let output = Path::new(&output);
    let name = output
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid CI output filename"))?;
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let bytes = serde_json::to_vec_pretty(&ledger)?;
    Directory::open(parent)
        .and_then(|dir| dir.create(name, &bytes))
        .map_err(io::Error::other)?;
    let digest = kvalah_protocol::hash::sha256(&bytes);
    serde_json::to_writer(
        io::stdout().lock(),
        &serde_json::json!({ "ledger_sha256": digest.to_string() }),
    )?;
    println!();
    Ok(())
}
