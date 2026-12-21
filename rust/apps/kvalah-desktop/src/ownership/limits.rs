//! Local operator settings for an explicitly marked physical lab. No job or
//! network message is an authority for these values. The pool ledger is shared
//! by all profiles and is never replaced by a limits change.
use super::{Directory, Domain, io, lock_quiescent};
use kvalah_governor::{Policy, Profile};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::Path;

const FILE: &str = "lab-compute-limits-v1.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    revision: u32,
    daily_hours: f64,
    cpu_target_pct: u8,
    gpu_target_pct: u8,
}

fn invalid() -> io::Error {
    io::Error::other("invalid local lab limits or revision")
}

impl Limits {
    fn apply(&self, mut base: Policy) -> io::Result<Policy> {
        if self.revision == 0 {
            return Err(invalid());
        }
        base.revision = self.revision;
        base.daily_hours = self.daily_hours;
        base.cpu_target_pct = self.cpu_target_pct;
        base.gpu_target_pct = self.gpu_target_pct;
        base.extended_hours = self.daily_hours > 12.;
        base.profile =
            if base.extended_hours || self.cpu_target_pct > 50 || self.gpu_target_pct > 50 {
                Profile::Full
            } else {
                Profile::Custom
            };
        base.validate().map_err(|_| invalid())?;
        Ok(base)
    }
}

fn lab(path: &Path) -> io::Result<Domain> {
    if std::env::var_os("KVALAH_LAB_AUTHORITY_DIR").is_none() {
        return Err(invalid());
    }
    // Domain verifies the host marker, profile binding and pool identity.
    Domain::open(Directory::open(path).map_err(io::Error::other)?)
}

pub(super) fn read(host: &Directory, base: Policy) -> io::Result<Policy> {
    let Some(bytes) = host.read(FILE, 512).map_err(io::Error::other)? else {
        return Ok(base);
    };
    serde_json::from_slice::<Limits>(&bytes)?.apply(base)
}

pub(crate) fn policy(path: &Path, base: Policy) -> io::Result<Policy> {
    let host = lab(path)?;
    read(&host, base)
}

fn replace(host: &Directory, base: Policy, args: &[OsString]) -> io::Result<Policy> {
    let [revision, hours, cpu, gpu] = args else {
        return Err(invalid());
    };
    let parse = |v: &OsString| v.clone().into_string().map_err(|_| invalid());
    if parse(revision)?.parse::<u32>().map_err(|_| invalid())? != base.revision {
        return Err(invalid());
    }
    let next = Limits {
        revision: base.revision.checked_add(1).ok_or_else(invalid)?,
        daily_hours: parse(hours)?.parse().map_err(|_| invalid())?,
        cpu_target_pct: parse(cpu)?.parse().map_err(|_| invalid())?,
        gpu_target_pct: parse(gpu)?.parse().map_err(|_| invalid())?,
    };
    let result = next.apply(base)?;
    host.replace(FILE, &serde_json::to_vec(&next)?)
        .map_err(io::Error::other)?;
    Ok(result)
}

pub(crate) fn configure(path: &Path, base: Policy, args: &[OsString]) -> io::Result<()> {
    let host = lab(path)?;
    let policy = if args.is_empty() {
        read(&host, base)?
    } else {
        let _lock = lock_quiescent(&host.profile)?;
        replace(&host, read(&host, base)?, args)?
    };
    println!("{}", serde_json::to_string(&policy)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn updates_are_revisioned_and_never_rewrite_the_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let host = Directory::open(tmp.path()).unwrap();
        host.create("compute-budget-v1.json", b"unchanged").unwrap();
        let reload = || read(&host, Policy::default()).unwrap();
        assert_eq!(reload(), Policy::default());
        let args = ["0", "24", "25", "25"].map(OsString::from);
        let first = replace(&host, reload(), &args).unwrap();
        assert_eq!(first, reload());
        assert!(replace(&host, reload(), &args).is_err());
        let lower = ["1", "2.5", "10", "0"].map(OsString::from);
        let second = replace(&host, reload(), &lower).unwrap();
        assert_eq!(second, reload());
        assert!(!second.extended_hours);
        assert_eq!(second.daily_hours, 2.5);
        assert_eq!(
            host.read("compute-budget-v1.json", 64).unwrap().unwrap(),
            b"unchanged"
        );
        host.replace(FILE, b"{}").unwrap();
        assert!(read(&host, Policy::default()).is_err());
    }

    #[test]
    fn only_budget_and_targets_can_change() {
        let base = Policy {
            pause_on_games: false,
            ..Default::default()
        };
        let mut limits = Limits {
            revision: 1,
            daily_hours: 24.,
            cpu_target_pct: 25,
            gpu_target_pct: 25,
        };
        assert_eq!(
            limits.apply(base.clone()).unwrap(),
            Policy {
                revision: 1,
                daily_hours: 24.,
                cpu_target_pct: 25,
                gpu_target_pct: 25,
                extended_hours: true,
                profile: Profile::Full,
                ..base.clone()
            }
        );
        limits.daily_hours = 24.01;
        assert!(limits.apply(base.clone()).is_err());
        limits.daily_hours = 3.5;
        limits.gpu_target_pct = 21;
        assert!(limits.apply(base).is_err());
        assert!(serde_json::from_str::<Limits>(r#"{"revision":1,"daily_hours":24,"cpu_target_pct":25,"gpu_target_pct":25,"only_idle":false}"#).is_err());
    }
}
