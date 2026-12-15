//! Lab operations never initialize a physical pool. Only the local operator can
//! enroll a fresh profile in an existing pool. The normal check is read-only.
use super::{Directory, domain, io};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const SESSION: &str = "engine-consent-v2.json";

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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Consent {
    version: u8,
    binding: String,
    config: String,
    identity: String,
    scope: String,
    generation: u64,
    issued: u64,
    expires: u64,
}

fn time() -> io::Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| denied())?
        .as_secs())
}

/// Presence of a path or marker alone is never permission to start work.
fn roots(path: &Path) -> io::Result<(Directory, Directory, Vec<u8>)> {
    if !cfg!(feature = "lab-engine")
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

pub(crate) fn enroll(
    path: &Path,
    config: &str,
    scope: &str,
    args: &[std::ffi::OsString],
) -> io::Result<()> {
    let [grant, identity, permission, seconds] = args else {
        return Err(denied());
    };
    let ttl = seconds
        .to_str()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| (1..=86400).contains(v))
        .ok_or_else(denied)?;
    let (profile, host, binding) = roots(path)?;
    active(&profile, &host)?;
    let local = digest(&read(&profile, "leaf.der", 16384)?);
    if grant.to_str() != Some(config)
        || identity.to_str() != Some(&local)
        || permission.to_str() != Some(scope)
    {
        return Err(denied());
    }
    let issued = time()?;
    let generation = getrandom::u64().map_err(|_| denied())?.max(1);
    let permit = Consent {
        version: 2,
        binding: digest(&binding),
        config: config.into(),
        identity: local,
        scope: scope.into(),
        generation,
        issued,
        expires: issued.checked_add(ttl).ok_or_else(denied)?,
    };
    // Require a pre-existing, readable ledger. Never use a fresh profile to reset it.
    super::load(&host)?;
    read(&host, "compute-budget-v1.json", 65536)?;
    let domain = domain::Domain::bind(profile, host)?;
    if read(&domain.profile, "host-binding-v1.json", 512)? != binding {
        return Err(denied());
    }
    active(&domain.profile, &domain)?;
    domain
        .profile
        .create(SESSION, &serde_json::to_vec(&permit)?)
        .map_err(io::Error::other)
}

pub(crate) struct Session {
    pub generation: u64,
    pub expires: u64,
}

/// Stop needs proof of local ownership and the same exact target. Expiry and
/// revocation only remove the right to compute, export or dispatch.
pub(crate) fn check(path: &Path, config: &str, scope: &str, stop: bool) -> io::Result<Session> {
    let (profile, host, binding) = roots(path)?;
    let p: Consent = serde_json::from_slice(&read(&profile, SESSION, 2048)?)?;
    if p.version != 2
        || p.generation == 0
        || p.scope != scope
        || p.config != config
        || p.binding != digest(&binding)
        || read(&profile, "host-binding-v1.json", 512)? != binding
        || p.identity != digest(&read(&profile, "leaf.der", 16384)?)
    {
        return Err(denied());
    }
    if !stop {
        active(&profile, &host)?;
        let now = time()?;
        if now < p.issued || now >= p.expires || p.expires - p.issued > 86400 {
            return Err(denied());
        }
    }
    Ok(Session {
        generation: p.generation,
        expires: p.expires,
    })
}

/// Pair delivery has a process-local automatic bucket. Until a shared
/// multi-peer sender exists, never multiply that budget across QA profiles.
pub(crate) fn delivery_lane(path: &Path) -> io::Result<std::fs::File> {
    let (profile, host, _) = roots(path)?;
    active(&profile, &host)?;
    let lane = host
        .lock_file("en-delivery-egress.lock")
        .map_err(io::Error::other)?;
    lane.try_lock().map_err(io::Error::other)?;
    Ok(lane)
}
