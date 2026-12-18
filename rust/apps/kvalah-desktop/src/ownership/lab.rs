//! Shared laboratory identity and profile binding. Each experiment owns its consent format.
pub(crate) mod engine;
#[cfg(feature = "memory-transfer-lab")]
mod memory;
#[cfg(feature = "memory-transfer-lab")]
pub(crate) use memory::{ActiveConsent, LabRole, Session, check, enroll, traffic_root};

use super::{Directory, domain, io};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "lab authority denied")
}
fn read(d: &Directory, name: &str, max: u64) -> io::Result<Vec<u8>> {
    d.read(name, max).map_err(|_| denied())?.ok_or_else(denied)
}
pub(crate) fn digest(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

fn time() -> io::Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| denied())?
        .as_secs())
}

/// Presence of a path or marker alone is never permission to start work.
fn roots(path: &Path, enabled: bool) -> io::Result<(Directory, Directory, Vec<u8>)> {
    if !enabled
        || !path.is_absolute()
        || !std::env::var_os("KVALAH_LAB_AUTHORITY_DIR")
            .is_some_and(|p| Path::new(&p).is_absolute())
    {
        return Err(denied());
    }
    let profile = Directory::open(path).map_err(|_| denied())?;
    if read(&profile, ".kvalah-desktop-lab", 64)? != crate::PROTOCOL.as_bytes() {
        return Err(denied());
    }
    let host = domain::root(&profile)?;
    let id = profile.identity().map_err(|_| denied())?;
    let pool = host.identity().map_err(|_| denied())?;
    let token = read(&host, "pool-id", 32)?;
    if token.len() != 32
        || pool == id
        || read(&host, ".kvalah-authority-lab", 64)? != b"kvalah-host-lab/1"
    {
        return Err(denied());
    }
    let binding = serde_json::to_vec(&(token, pool, id))?;
    Ok((profile, host, binding))
}

fn active(profile: &Directory, host: &Directory) -> io::Result<()> {
    for d in [profile, host] {
        if d.read("revoked", 64).map_err(|_| denied())?.is_some() {
            return Err(denied());
        }
    }
    Ok(())
}

// An independent experiment uses its own profile. Serialize simultaneous enrollments so
// one Stop marker can never cancel two independently issued grants in the same directory.
fn lock_grant(profile: &Directory, other_receipt: &str) -> io::Result<std::fs::File> {
    let lock = profile
        .lock_file(".lab-consent-lock")
        .map_err(io::Error::other)?;
    lock.lock()?;
    if profile
        .read(other_receipt, 2048)
        .map_err(|_| denied())?
        .is_some()
    {
        return Err(denied());
    }
    Ok(lock)
}
