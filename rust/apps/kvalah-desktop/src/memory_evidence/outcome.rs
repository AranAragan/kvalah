//! Offline publication, verification and historical decoding of attempt records.
use super::{read_member, write_member};
use kvalah_memory_lab::attempt_outcome;
use serde::de::DeserializeOwned;
use std::{ffi::OsString, io, path::Path};

const LIMIT: u64 = 64 * 1024;

fn load<T: DeserializeOwned>(file: &OsString) -> io::Result<T> {
    let raw = read_member(Path::new(file), LIMIT)?;
    Ok(serde_json::from_slice(
        raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw),
    )?)
}

pub(crate) fn cli(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let args: Vec<_> = args.collect();
    match args.as_slice() {
        [action, source, output] if action == "create" => {
            let record = attempt_outcome::classify(load(source)?)?;
            let mut raw = serde_json::to_vec_pretty(&serde_json::to_value(record)?)?;
            raw.push(b'\n');
            write_member(Path::new(output), &raw)
        }
        [action, source] if action == "verify" => attempt_outcome::verify(load(source)?),
        [action, ended, last, origin] if action == "legacy" => {
            let origin = origin.to_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid legacy producer")
            })?;
            let record = attempt_outcome::decode_legacy(&load(ended)?, &load(last)?, origin)?;
            serde_json::to_writer_pretty(io::stdout().lock(), &record)?;
            println!();
            Ok(())
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected create FACTS OUTPUT, verify RECORD, or legacy ENDED LAST_FRAME PRODUCER",
        )),
    }
}
