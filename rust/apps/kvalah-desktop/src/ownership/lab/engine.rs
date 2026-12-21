//! Native Engine consent and paced delivery share the host authority.
use super::super::{domain, io};
pub(crate) use super::digest;
use super::{active, denied, lock_grant, read, roots, time};
use serde::{Deserialize, Serialize};
use std::path::Path;

const SESSION: &str = "engine-consent-v2.json";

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
    let (profile, host, binding) = roots(path, cfg!(feature = "lab-engine"))?;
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
    super::super::load(&host)?;
    read(&host, "compute-budget-v1.json", 65536)?;
    let _profile_grant = lock_grant(&profile, "memory-consent-v2.json")?;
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
    bound_session(path, config, scope, stop).map(|(_, session)| session)
}

fn bound_session(
    path: &Path,
    config: &str,
    scope: &str,
    stop: bool,
) -> io::Result<(super::Directory, Session)> {
    let (profile, host, binding) = roots(path, cfg!(feature = "lab-engine"))?;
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
    Ok((
        host,
        Session {
            generation: p.generation,
            expires: p.expires,
        },
    ))
}

pub(crate) fn checkpoint_store(
    path: &Path,
    config: &str,
    scope: &str,
    generation: u64,
) -> io::Result<super::Directory> {
    if !matches!(scope, "en-a0-commit/1" | "en-a0-continue/2") {
        return Err(denied());
    }
    let (host, session) = bound_session(path, config, scope, false)?;
    if session.generation != generation {
        return Err(denied());
    }
    Ok(host)
}

/// Exactly one process can pace outgoing delivery. Its two scoped peers
/// must share a bucket and join before the owning lane is released.
pub(crate) fn delivery_lane(path: &Path) -> io::Result<std::fs::File> {
    let (profile, host, _) = roots(path, cfg!(feature = "lab-engine"))?;
    active(&profile, &host)?;
    let lane = host
        .lock_file("en-delivery-egress.lock")
        .map_err(io::Error::other)?;
    lane.try_lock().map_err(io::Error::other)?;
    Ok(lane)
}
