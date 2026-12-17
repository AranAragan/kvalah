//! In-process MT01 storage lease. No CUDA work, no shell dispatch.
use super::*;
use crate::ownership::{Lease, lab};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    endpoint: SocketAddrV4,
    peer: Ipv4Addr,
    rendezvous: bool,
    pin: String,
    protocol: String,
    uuid: String,
}

impl Request {
    fn validate(&self) -> io::Result<()> {
        if self.protocol != "728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51"
            || !self.endpoint.ip().is_private()
            || *self.endpoint.ip() == self.peer
            || !self.peer.is_private()
            || self.endpoint.port() != if self.rendezvous { 47542 } else { 45891 }
            || self.pin.len() != 64
            || !self.pin.bytes().all(|v| v.is_ascii_hexdigit())
        {
            return Err(invalid());
        }
        Ok(())
    }
}

pub(super) fn command(path: &Path, mode: &OsStr, args: &[OsString]) -> io::Result<()> {
    const SCOPE: &str = "mt01-cache";
    let dir = Directory::open(path).map_err(io::Error::other)?;
    let bytes = required(&dir, "cache.json")?;
    let digest = lab::digest(&bytes);
    if mode == "--cache-stop" && args.is_empty() {
        lab::check(path, &digest, SCOPE, true)?;
        return dir.create("revoked", b"cache").map_err(io::Error::other);
    }
    if mode == "--cache-reconcile" {
        let [generation] = args else {
            return Err(invalid());
        };
        let session = lab::check(path, &digest, SCOPE, true)?;
        if required(&dir, "consumed")? != session.generation.to_string().as_bytes()
            || required(&dir, "revoked")? != b"cache"
            || path.join("terminal").try_exists()?
        {
            return Err(invalid());
        }
        let expected = generation
            .to_str()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(invalid)?;
        return crate::ownership::reconcile_cache(dir, expected);
    }
    enabled(path)?;
    let req: Request = serde_json::from_slice(&bytes)?;
    req.validate()?;
    if std::env::current_dir()?.canonicalize()? != path.canonicalize()?
        || required(&dir, "leaf.der")? != required(&dir, "identity.der")?
    {
        return Err(invalid());
    }
    if mode == "--cache-consent" {
        return lab::enroll(path, &digest, SCOPE, args);
    }
    if mode != "--cache-run" || !args.is_empty() {
        return Err(invalid());
    }
    let session = lab::check(path, &digest, SCOPE, false)?;
    let mut monitor = Monitor::new(path, &req.uuid, true)?;
    let policy = monitor.governor.policy();
    if policy.cpu_target_pct > 25
        || policy.gpu_target_pct > 25
        || monitor.governor.remaining_wall_ms() < 930000
    {
        return Err(invalid());
    }
    let mut checked = None::<Instant>;
    let started = Instant::now();
    let mut guard = || {
        let current = lab::check(path, &digest, SCOPE, false)?;
        if started.elapsed() >= Duration::from_secs(890)
            || current.expires != session.expires
            || current.generation != session.generation
            || lab::digest(&required(&dir, "cache.json")?) != digest
        {
            return Err(invalid());
        }
        if checked.is_none_or(|t| t.elapsed() >= Duration::from_millis(400)) {
            monitor.check(false)?;
            checked = Some(Instant::now());
        }
        Ok(())
    };
    guard()?;
    dir.create("consumed", session.generation.to_string().as_bytes())
        .map_err(io::Error::other)?;
    let mut lease = Lease::take(path, Workload::ModelTransfer)?;
    let result = lease.start_meter().and_then(|()| {
        kvalah_memory_lab::storage(
            req.endpoint,
            req.peer,
            req.rendezvous,
            &req.pin,
            &req.protocol,
            &mut guard,
        )
    });
    // All network I/O and file writes are synchronous. storage has dropped
    // its sockets and store on either result before the meter is stopped.
    lease.quiesced()?;
    result?;
    guard()?;
    dir.create("terminal", session.generation.to_string().as_bytes())
        .map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bound_to_private_role_and_exact_context() {
        let mut r = Request {
            endpoint: "10.1.2.3:45891".parse().unwrap(),
            peer: "10.1.2.4".parse().unwrap(),
            rendezvous: false,
            pin: "a".repeat(64),
            uuid: String::new(),
            protocol: "728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51".into(),
        };
        r.validate().unwrap();
        r.rendezvous = true;
        assert!(r.validate().is_err());
        r.endpoint.set_port(47542);
        r.validate().unwrap();
        r.protocol.clear();
        assert!(r.validate().is_err());
    }
}
