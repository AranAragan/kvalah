//! Memory Transfer consent, active-use roles and host-anchored receipts.
use super::super::{Directory, domain, io};
use super::{active, denied, digest, lock_grant, read, roots, time};
use kvalah_memory_lab::ui_qualification::{EXECUTOR_SCOPE, PROVIDER_SCOPE};
use serde::{Deserialize, Serialize};
use std::path::Path;

const SESSION: &str = "memory-consent-v2.json";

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active: Option<ActiveConsent>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LabRole {
    Preflight,
    Score,
    Read,
    Write,
}

fn allows(scope: &str, role: LabRole) -> bool {
    match scope {
        "mt01-cache" => matches!(role, LabRole::Preflight | LabRole::Read | LabRole::Write),
        "mt01-fragment"
        | "mt01-short-read"
        | "mt01-campaign-read"
        | "mt01-cache-qualification-read-v1"
        | PROVIDER_SCOPE => {
            matches!(role, LabRole::Preflight | LabRole::Read)
        }
        "mt01-score-local" => matches!(role, LabRole::Preflight | LabRole::Score),
        "mt01-score-short"
        | "mt01-score-short-four"
        | "mt01-score-short-cache-v1"
        | EXECUTOR_SCOPE
        | "mt01-score-four" => {
            matches!(role, LabRole::Preflight | LabRole::Score | LabRole::Read)
        }
        "mt01-score-three" | "mt01-score-phone" | "mt01-score-drop" => true,
        _ => false,
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActiveConsent {
    policy: String,
    roles: Vec<LabRole>,
}

impl ActiveConsent {
    fn valid(&self, scope: &str) -> bool {
        !self.roles.is_empty()
            && self.roles.len() <= 4
            && self
                .roles
                .iter()
                .enumerate()
                .all(|(i, &role)| allows(scope, role) && !self.roles[..i].contains(&role))
    }

    pub(crate) fn includes(
        &self,
        role: LabRole,
        policy: &kvalah_governor::Policy,
    ) -> io::Result<()> {
        if self.roles.contains(&role) && self.policy == digest(&serde_json::to_vec(policy)?) {
            Ok(())
        } else {
            Err(denied())
        }
    }
}

fn new_active(
    host: &Directory,
    scope: &str,
    permission: &str,
    base: kvalah_governor::Policy,
) -> io::Result<Option<ActiveConsent>> {
    if permission == scope {
        return Ok(None);
    }
    let (name, list) = permission.split_once(":active:").ok_or_else(denied)?;
    if name != scope || list.len() > 60 {
        return Err(denied());
    }
    let roles = list
        .split(',')
        .map(|role| match role {
            "preflight" => Ok(LabRole::Preflight),
            "score" => Ok(LabRole::Score),
            "read" => Ok(LabRole::Read),
            "write" => Ok(LabRole::Write),
            _ => Err(denied()),
        })
        .collect::<io::Result<Vec<_>>>()?;
    // The explicit policy revision comes from the existing device authority.
    let policy = super::super::limits::read(host, base)?;
    if policy.revision == 0 || policy.cpu_target_pct > 25 || policy.gpu_target_pct > 25 {
        return Err(denied());
    }
    let consent = ActiveConsent {
        policy: digest(&serde_json::to_vec(&policy)?),
        roles,
    };
    if !consent.valid(scope) {
        return Err(denied());
    }
    Ok(Some(consent))
}

pub(crate) fn traffic_root(path: &Path) -> io::Result<Directory> {
    roots(path, cfg!(feature = "memory-transfer-lab")).map(|(_, host, _)| host)
}

fn anchored_scope(scope: &str) -> bool {
    scope.starts_with("mt01-score-")
        || matches!(
            scope,
            "mt01-fragment"
                | "mt01-short-read"
                | "mt01-campaign-read"
                | "mt01-cache-qualification-read-v1"
                | PROVIDER_SCOPE
        )
}

fn requires_host_grant(scope: &str) -> bool {
    matches!(
        scope,
        "mt01-fragment"
            | "mt01-short-read"
            | "mt01-score-short"
            | "mt01-score-short-four"
            | "mt01-score-short-cache-v1"
            | EXECUTOR_SCOPE
            | "mt01-score-four"
            | "mt01-campaign-read"
            | "mt01-cache-qualification-read-v1"
            | PROVIDER_SCOPE
    )
}

fn host_grant(binding: &str) -> String {
    format!("mt01-score-grant-{binding}.json")
}

pub(crate) fn enroll(
    path: &Path,
    config: &str,
    scope: &str,
    args: &[std::ffi::OsString],
    base: kvalah_governor::Policy,
) -> io::Result<()> {
    let [grant, identity, permission, seconds] = args else {
        return Err(denied());
    };
    let ttl = seconds
        .to_str()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| (1..=1500).contains(v))
        .ok_or_else(denied)?;
    let (profile, host, binding) = roots(path, cfg!(feature = "memory-transfer-lab"))?;
    active(&profile, &host)?;
    let local = digest(&read(&profile, "leaf.der", 16384)?);
    if grant.to_str() != Some(config) || identity.to_str() != Some(&local) {
        return Err(denied());
    }
    let coexist = new_active(&host, scope, permission.to_str().ok_or_else(denied)?, base)?;
    let issued = time()?;
    let generation = getrandom::u64().map_err(|_| denied())?.max(1);
    let anchored = anchored_scope(scope);
    let permit = Consent {
        version: 2 + u8::from(coexist.is_some()) + 2 * u8::from(anchored),
        binding: digest(&binding),
        config: config.into(),
        identity: local,
        scope: scope.into(),
        generation,
        issued,
        expires: issued.checked_add(ttl).ok_or_else(denied)?,
        active: coexist,
    };
    // Require a pre-existing, readable ledger. Never use a fresh profile to reset it.
    super::super::load(&host)?;
    read(&host, "compute-budget-v1.json", 65536)?;
    let _profile_grant = lock_grant(&profile, "engine-consent-v2.json")?;
    let domain = domain::Domain::bind(profile, host)?;
    if read(&domain.profile, "host-binding-v1.json", 512)? != binding {
        return Err(denied());
    }
    active(&domain.profile, &domain)?;
    if domain
        .profile
        .read(SESSION, 2048)
        .map_err(|_| denied())?
        .is_some()
    {
        return Err(denied());
    }
    let raw = serde_json::to_vec(&permit)?;
    if anchored {
        // The profile contains a receipt, not the sole source of authority.
        // A crash between these writes burns the grant without admitting a process.
        domain
            .create(&host_grant(&permit.binding), &raw)
            .map_err(io::Error::other)?;
    }
    domain
        .profile
        .create(SESSION, &raw)
        .map_err(io::Error::other)
}

pub(crate) struct Session {
    pub generation: u64,
    pub expires: u64,
    pub active: Option<ActiveConsent>,
    #[cfg(windows)]
    pub issued: u64,
    #[cfg(windows)]
    pub binding: String,
    #[cfg(windows)]
    pub identity: String,
    #[cfg(windows)]
    pub receipt: String,
    #[cfg(windows)]
    pub anchored: bool,
}

/// Stop needs proof of local ownership and the same exact target. Expiry and
/// revocation only remove the right to compute, export or dispatch.
pub(crate) fn check(path: &Path, config: &str, scope: &str, stop: bool) -> io::Result<Session> {
    let (profile, host, binding) = roots(path, cfg!(feature = "memory-transfer-lab"))?;
    let raw = read(&profile, SESSION, 2048)?;
    let p: Consent = serde_json::from_slice(&raw)?;
    let anchored = matches!(p.version, 4 | 5);
    let version = p.version - 2 * u8::from(anchored);
    if !match &p.active {
        None => version == 2,
        Some(active) => version == 3 && active.valid(scope),
    } || p.generation == 0
        || p.scope != scope
        || p.config != config
        || p.binding != digest(&binding)
        || read(&profile, "host-binding-v1.json", 512)? != binding
        || p.identity != digest(&read(&profile, "leaf.der", 16384)?)
    {
        return Err(denied());
    }
    if (requires_host_grant(scope) && !anchored)
        || (anchored
            && (!anchored_scope(scope) || read(&host, &host_grant(&p.binding), 2048)? != raw))
    {
        return Err(denied());
    }
    if !stop {
        active(&profile, &host)?;
        let now = time()?;
        if now < p.issued || now >= p.expires || p.expires - p.issued > 1500 {
            return Err(denied());
        }
    }
    Ok(Session {
        generation: p.generation,
        expires: p.expires,
        active: p.active,
        #[cfg(windows)]
        issued: p.issued,
        #[cfg(windows)]
        binding: p.binding,
        #[cfg(windows)]
        identity: p.identity,
        #[cfg(windows)]
        receipt: digest(&raw),
        #[cfg(windows)]
        anchored,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_roles_require_the_existing_host_authority_receipt() {
        for scope in [
            "mt01-fragment",
            "mt01-short-read",
            "mt01-score-short",
            "mt01-score-short-four",
            PROVIDER_SCOPE,
            EXECUTOR_SCOPE,
        ] {
            assert!(anchored_scope(scope) && requires_host_grant(scope));
        }
        assert!(!requires_host_grant("mt01-cache"));
        assert!(!requires_host_grant("mt01-score-local"));
        assert!(allows(PROVIDER_SCOPE, LabRole::Read));
        assert!(!allows(PROVIDER_SCOPE, LabRole::Score));
        assert!(allows(EXECUTOR_SCOPE, LabRole::Score));
        assert!(!allows(EXECUTOR_SCOPE, LabRole::Write));
    }
}
