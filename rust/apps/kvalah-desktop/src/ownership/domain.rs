//! One conservative compute pool per trusted launcher and local account.
//! Profiles identify accounting sources, never independent physical adapters.
use super::{Directory, Fence, ResourceLock, io};
use std::{ops::Deref, path::PathBuf};
const BINDING: &str = "host-binding-v1.json";
const FENCE: &str = "resource-ownership.json";
const LEDGER: &str = "compute-budget-v1.json";

pub(super) type Identity = (u64, u64);

pub(super) struct Domain {
    pub profile: Directory,
    pub id: Identity,
    host: Directory,
}
impl Deref for Domain {
    type Target = Directory;
    fn deref(&self) -> &Directory {
        &self.host
    }
}

pub(super) fn root(profile: &Directory) -> io::Result<Directory> {
    // Unit tests each own an isolated simulated host. Executables always use
    // the principal root or an explicitly marked, private laboratory host.
    if cfg!(test) {
        return profile.try_clone().map_err(io::Error::other);
    }
    if let Some(path) = std::env::var_os("KVALAH_LAB_AUTHORITY_DIR") {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err(io::Error::other("invalid authority root"));
        }
        let dir = Directory::open(&path).map_err(io::Error::other)?;
        if dir
            .read(".kvalah-authority-lab", 64)
            .map_err(io::Error::other)?
            .as_deref()
            != Some(b"kvalah-host-lab/1")
        {
            return Err(io::Error::other("unmarked lab authority"));
        }
        return Ok(dir);
    }
    let home = std::env::home_dir().ok_or_else(|| io::Error::other("missing local authority"))?;
    Directory::open(&home)
        .and_then(|d| d.child(".kvalah-host-v1", true))
        .map_err(io::Error::other)
}

impl Domain {
    pub fn open(profile: Directory) -> io::Result<Self> {
        let host = root(&profile)?;
        Self::bind(profile, host)
    }

    pub fn bind(profile: Directory, host: Directory) -> io::Result<Self> {
        let id = profile.identity().map_err(io::Error::other)?;
        let host_id = host.identity().map_err(io::Error::other)?;
        if id == host_id && !cfg!(test) {
            return Err(io::Error::other("separate authority directory required"));
        }
        let lock = host.lock_file(".enroll-lock").map_err(io::Error::other)?;
        lock.lock()?;
        let _guard = ResourceLock(lock);
        let enrollment = profile.read(BINDING, 512).map_err(io::Error::other)?;
        let domain = match host.read("pool-id", 32).map_err(io::Error::other)? {
            Some(token) if token.len() == 32 => token,
            None if enrollment.is_none() => {
                let mut token = [0; 32];
                getrandom::fill(&mut token)
                    .map_err(|_| io::Error::other("pool identity unavailable"))?;
                // Failure during initialization leaves the pool closed for inspection.
                host.create(FENCE, &serde_json::to_vec(&Fence::default())?)
                    .map_err(io::Error::other)?;
                super::budget::initialize(&host)?;
                host.create("pool-id", &token).map_err(io::Error::other)?;
                token.to_vec()
            }
            _ => return Err(io::Error::other("authority identity unavailable")),
        };
        let binding = serde_json::to_vec(&(domain, host_id, id))?;
        if let Some(saved) = enrollment {
            if binding != saved {
                return Err(io::Error::other("authority binding changed"));
            }
        } else {
            // Legacy owners and ledgers cannot be guessed or silently reset.
            if id != host_id
                && (profile
                    .read(FENCE, 4096)
                    .map_err(io::Error::other)?
                    .is_some()
                    || profile
                        .read(LEDGER, 65536)
                        .map_err(io::Error::other)?
                        .is_some())
            {
                return Err(io::Error::other("authority migration required"));
            }
            profile
                .create(BINDING, &binding)
                .map_err(io::Error::other)?;
        }
        Ok(Self { host, profile, id })
    }

    pub fn verify_source(&self, record: &Fence) -> io::Result<()> {
        if record.owner.is_some() && record.profile != Some(self.id) {
            return Err(io::Error::other("RESOURCE_QUIESCENCE_UNCONFIRMED"));
        }
        Ok(())
    }

    pub fn mirror(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        if self.id != self.host.identity().map_err(io::Error::other)? {
            self.profile
                .replace(name, bytes)
                .map_err(io::Error::other)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn enrolled_profile_cannot_start_over_or_import_an_unverified_ledger() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let p = tempfile::tempdir().unwrap();
        let open = |root: &tempfile::TempDir| Directory::open(root.path()).unwrap();
        Domain::bind(open(&p), open(&a)).unwrap();
        Domain::bind(open(&p), open(&a)).unwrap();
        assert!(Domain::bind(open(&p), open(&b)).is_err());
        let legacy = tempfile::tempdir().unwrap();
        open(&legacy).create(LEDGER, b"unknown").unwrap();
        assert!(Domain::bind(open(&legacy), open(&a)).is_err());
        open(&a).remove(FENCE).unwrap();
        let pool = Domain::bind(open(&p), open(&a)).unwrap();
        assert!(super::super::load(&pool).is_err());
    }
}
