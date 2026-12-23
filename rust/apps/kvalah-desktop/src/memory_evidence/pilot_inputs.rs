//! Offline checks of the original pilot assets.
use super::{DOCUMENT_LIMIT, write_member};
use kvalah_memory_lab::pilot_inputs::FrozenTokens;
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
