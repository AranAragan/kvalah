//! Offline release regression for a fragment with an independently pinned digest.
use super::{Hash, LEN, Store, check, hex, parse_id, read_limited, vector};
use serde_json::{Value, json};
use std::{fs, io, path::Path};

pub(super) fn replay(root: &Path, id: &Hash, data: &[u8]) -> io::Result<()> {
    vector(data, id).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "closed fragment differs from its pinned digest or vector format",
        )
    })?;
    fs::create_dir(root)?;
    let mut initial = Store::open(root.to_owned())?;
    check(initial.get(id)?.is_none() && initial.put(id, data)?)?;
    drop(initial);

    let mut reopened = Store::open(root.to_owned())?;
    check(!reopened.put(id, data)? && reopened.count == 1)?;
    check(reopened.get(id)?.as_deref() == Some(data))?;

    let mut damaged = data.to_owned();
    damaged[99] ^= 1;
    check(reopened.put(id, &damaged).is_err())?;
    fs::write(root.join(hex(id)), damaged)?;
    check(reopened.get(id).is_err())
}

/// Reproduce the checked store operations in a new private cache.
pub fn verify(data: &[u8], expected: &str, cache: &Path) -> io::Result<Value> {
    let id = parse_id(expected)?;
    check(hex(&id) == expected)?;
    replay(cache, &id, data)?;
    Ok(json!({
        "schema":1,
        "kind":"real_fragment_retry_and_corruption",
        "fragment_sha256":expected,
        "bytes":LEN,
        "retries_created_new_entries":0,
        "conflicting_write_rejected":true,
        "corrupt_cache_read_rejected":true
    }))
}

pub(super) fn command(path: &Path, expected: &str, cache: &Path) -> io::Result<()> {
    let data = read_limited(path, LEN as u64)?;
    let result = verify(&data, expected, cache)?;
    serde_json::to_writer(io::stdout().lock(), &result)?;
    println!();
    Ok(())
}
