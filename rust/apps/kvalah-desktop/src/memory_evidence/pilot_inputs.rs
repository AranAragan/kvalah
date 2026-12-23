//! Offline checks of the original pilot assets.
use super::{DOCUMENT_LIMIT, read_member, write_member};
use kvalah_memory_lab::{
    pilot_inputs::FrozenTokens,
    pilot_score::{self, Member},
};
use kvalah_storage::Directory;
use std::{ffi::OsString, io, path::Path};

fn required(dir: &Directory, name: &str) -> io::Result<Vec<u8>> {
    dir.read(name, DOCUMENT_LIMIT)
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing frozen pilot file: {name}"),
            )
        })
}

pub(crate) fn cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(operation), Some(root), Some(output), None) =
        (args.next(), args.next(), args.next(), args.next())
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected coverage or row-plan, private pilot root and a new report",
        ));
    };
    let operation = match operation.to_str() {
        Some(name @ ("coverage" | "row-plan")) => name,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected coverage or row-plan",
            ));
        }
    };
    let root = Directory::open(Path::new(&root)).map_err(io::Error::other)?;
    let evidence = root.child("evidence", false).map_err(io::Error::other)?;
    let vault = root.child("vault", false).map_err(io::Error::other)?;
    let tokens = vault.child("tokens-a", false).map_err(io::Error::other)?;
    let manifest = FrozenTokens::verify(&required(&evidence, "tokens-a.json")?)?;
    let data = if operation == "coverage" {
        serde_json::to_vec_pretty(&manifest.coverage(|name| required(&tokens, name))?)?
    } else {
        let donor = vault.child("deepseek", false).map_err(io::Error::other)?;
        let mut weights = donor
            .open_file("model.safetensors")
            .map_err(io::Error::other)?;
        serde_json::to_vec_pretty(
            &manifest.compare_model_rows(&mut weights, |name| required(&tokens, name))?,
        )?
    };
    write_member(Path::new(&output), &data)
}

pub(crate) fn score_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(root), Some(lock), Some(pin), Some(output), None) = (
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
    ) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected private pilot root, frozen prediction lock, external SHA-256 and a new report",
        ));
    };
    let pin = pin.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid prediction lock SHA-256",
        )
    })?;
    let root = Directory::open(Path::new(&root)).map_err(io::Error::other)?;
    let evidence = root.child("evidence", false).map_err(io::Error::other)?;
    let test = root
        .child("vault", false)
        .and_then(|vault| vault.child("arc-a", false))
        .and_then(|arc| arc.child("test", false))
        .map_err(io::Error::other)?;
    let lock = Path::new(&lock);
    let predictions = Directory::open(
        lock.parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )
    .map_err(io::Error::other)?;
    let report = pilot_score::evaluate(
        &required(&evidence, "arc-a.json")?,
        &read_member(lock, DOCUMENT_LIMIT)?,
        pin,
        |member| match member {
            Member::Inputs => required(&test, "inputs.json"),
            Member::Labels => required(&test, "labels.json"),
            Member::Donor => required(&predictions, "donor.json"),
            Member::Target => required(&predictions, "target.json"),
        },
    )?;
    write_member(Path::new(&output), &serde_json::to_vec_pretty(&report)?)
}
