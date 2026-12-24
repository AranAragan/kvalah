//! In-process MT01 storage lease. No CUDA work, no shell dispatch.
use super::*;
use crate::ownership::{
    Lease,
    lab::{self, LabRole},
    lab_traffic,
};
use kvalah_memory_lab::{
    ReadGrant, StorageAction,
    campaign_readiness::{self, Device, LocalObservation},
    host_quota::{self, ProviderReceipt},
    ui_qualification::PROVIDER_SCOPE,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    endpoint: SocketAddrV4,
    peer: Ipv4Addr,
    rendezvous: bool,
    pin: String,
    protocol: String,
    uuid: String,
    #[serde(default)]
    traffic_limit_bytes: Option<u64>,
    #[serde(default)]
    fragment: Option<ReadGrant>,
    #[serde(default)]
    fragment_executable: Option<String>,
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
        if let Some(fragment) = &self.fragment {
            if self.rendezvous && matches!(fragment, ReadGrant::Single(_))
                || fragment.planned_role().is_some_and(|role| {
                    self.rendezvous != (role == kvalah_memory_lab::short_pages::Role::Rog)
                        || role == kvalah_memory_lab::short_pages::Role::S21
                })
            {
                return Err(invalid());
            }
            fragment.validate()?;
            let expected = self.fragment_executable.as_deref().ok_or_else(invalid)?;
            kvalah_transport::parse_certificate_pin(expected).map_err(|_| invalid())?;
        } else if self.fragment_executable.is_some() {
            return Err(invalid());
        }
        Ok(())
    }
}

pub(super) fn command(path: &Path, mode: &OsStr, args: &[OsString]) -> io::Result<()> {
    let authority = lab::traffic_root(path)?;
    let dir = Directory::open(path).map_err(io::Error::other)?;
    let profile_bytes = || {
        dir.read("cache.json", 48 * 1024)
            .map_err(io::Error::other)?
            .ok_or_else(invalid)
    };
    let bytes = profile_bytes()?;
    let digest = lab::digest(&bytes);
    let req: Request = serde_json::from_slice(&bytes)?;
    req.validate()?;
    let campaign = matches!(req.fragment, Some(ReadGrant::Campaign(_)));
    let ui = matches!(req.fragment, Some(ReadGrant::UiQualification(_)));
    if !campaign && bytes.len() > 16384 {
        return Err(invalid());
    }
    let scope = match req.fragment.as_ref() {
        Some(ReadGrant::Single(_)) => "mt01-fragment",
        Some(ReadGrant::Short(_)) => "mt01-short-read",
        Some(ReadGrant::Campaign(_)) => "mt01-campaign-read",
        Some(ReadGrant::Qualification(_)) => "mt01-cache-qualification-read-v1",
        Some(ReadGrant::UiQualification(_)) => PROVIDER_SCOPE,
        None => "mt01-cache",
    };
    if mode == "--cache-stop" && args.is_empty() {
        lab::check(path, &digest, scope, true)?;
        return dir.create("revoked", b"cache").map_err(io::Error::other);
    }
    if mode == "--cache-reconcile" {
        let [generation] = args else {
            return Err(invalid());
        };
        let session = lab::check(path, &digest, scope, true)?;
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
        crate::ownership::reconcile_cache(dir, expected)?;
        return lab_traffic::finish_uncertain(
            &authority,
            &format!("cache/{:016x}", session.generation),
        );
    }
    base_enabled(path)?;
    if std::env::current_dir()?.canonicalize()? != path.canonicalize()?
        || required(&dir, "leaf.der")? != required(&dir, "identity.der")?
    {
        return Err(invalid());
    }
    if let Some(expected) = &req.fragment_executable {
        let image = std::env::current_exe()?;
        if std::fs::metadata(&image)?.len() > 64 << 20
            || lab::digest(&std::fs::read(image)?) != *expected
        {
            return Err(invalid());
        }
    }
    if mode == "--cache-consent" {
        return lab::enroll(path, &digest, scope, args, host::platform_default_policy());
    }
    let check_only = mode == "--cache-fragment-check" && req.fragment.is_some();
    let readiness = if mode == "--cache-campaign-readiness"
        || mode == "--cache-ui-qualification-readiness"
    {
        let source = match (mode.to_str(), req.fragment.as_ref()) {
            (Some("--cache-campaign-readiness"), Some(ReadGrant::Campaign(grant))) => grant.role,
            (
                Some("--cache-ui-qualification-readiness"),
                Some(ReadGrant::UiQualification(grant)),
            ) => grant.role,
            _ => return Err(invalid()),
        };
        let [scope, expires] = args else {
            return Err(invalid());
        };
        let scope = scope.to_str().ok_or_else(invalid)?;
        kvalah_transport::parse_certificate_pin(scope).map_err(|_| invalid())?;
        let expires = expires
            .to_str()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(invalid)?;
        Some((source, scope, expires))
    } else {
        None
    };
    if readiness.is_none() && ((mode != "--cache-run" && !check_only) || !args.is_empty()) {
        return Err(invalid());
    }
    // The UI read scope requires the same host grant on both provider platforms.
    let session = lab::check(path, &digest, scope, false)?;
    let mut monitor = Monitor::new(path, &req.uuid, true)?;
    monitor.coexist = crate::http::compute::physical::coexist::Runtime::new(&session, &digest)?;
    let policy = monitor.governor.policy();
    if policy.cpu_target_pct > 25
        || policy.gpu_target_pct > 25
        || monitor.governor.remaining_wall_ms()
            < if req.fragment.is_some() && !campaign {
                90_000
            } else {
                930_000
            }
    {
        return Err(invalid());
    }
    let revision = policy.revision;
    let available = monitor
        .governor
        .traffic_remaining(Some(kvalah_governor::Network::Lan));
    let network = authority;
    let operation = format!("cache/{:016x}", session.generation);
    let available = available.min(req.traffic_limit_bytes.unwrap_or(u64::MAX));
    let request = if let Some(fragment) = &req.fragment {
        kvalah_memory_lab::planned_wire_window((fragment.reads().len() + 1) as u32)?
    } else {
        kvalah_memory_lab::STORAGE_WIRE_WINDOW
    };
    let mut checked = [None::<Instant>; 3];
    let started = Instant::now();
    let mut guard = |action| {
        let role = match action {
            StorageAction::Setup => LabRole::Preflight,
            StorageAction::Read => LabRole::Read,
            StorageAction::Write => LabRole::Write,
        };
        let authority = std::env::var_os("KVALAH_LAB_AUTHORITY_DIR").ok_or_else(invalid)?;
        if started.elapsed()
            >= Duration::from_secs(if req.fragment.is_some() && !campaign {
                75
            } else {
                890
            })
            || path.join("revoked").try_exists()?
            || Path::new(&authority).join("revoked").try_exists()?
        {
            return Err(invalid());
        }
        let slot = match action {
            StorageAction::Setup => 0,
            StorageAction::Read => 1,
            StorageAction::Write => 2,
        };
        if checked[slot].is_none_or(|t| t.elapsed() >= Duration::from_millis(400)) {
            let current = lab::check(path, &digest, scope, false)?;
            let configured =
                crate::ownership::limits::policy(path, host::platform_default_policy())?;
            if configured.revision != revision
                || current.expires != session.expires
                || current.generation != session.generation
                || current.active != session.active
                || lab::digest(&profile_bytes()?) != digest
            {
                return Err(invalid());
            }
            monitor.cache_gate(role)?;
            checked[slot] = Some(Instant::now());
        }
        Ok(())
    };
    guard(StorageAction::Setup)?;
    if let Some((role, scope, expires)) = readiness {
        let grant = req.fragment.as_ref().ok_or_else(invalid)?.subject()?;
        let leaf = required(&dir, "leaf.der")?;
        let binary = req.fragment_executable.as_deref().ok_or_else(invalid)?;
        let signed = crate::ownership::memory_idle_observation(&network, |_| {
            if dir
                .read("consumed", 64)
                .map_err(io::Error::other)?
                .is_some()
            {
                return Err(invalid());
            }
            guard(StorageAction::Read)?;
            let remaining = lab_traffic::remaining(&network, available)?;
            campaign_readiness::sign_local_observation(LocalObservation {
                role,
                scope,
                generation: &session.generation.to_string(),
                device: Device {
                    pin: &lab::digest(&leaf),
                    binary,
                    planned_bytes: request,
                    read_grant: Some(&grant),
                },
                expires_ms: expires.min(session.expires.checked_mul(1000).ok_or_else(invalid)?),
                remaining_bytes: remaining,
                debt_percent_ms: None,
            })
        })?
        .ok_or_else(invalid)?;
        println!("{}", String::from_utf8(signed).map_err(io::Error::other)?);
        return Ok(());
    }
    if check_only {
        if dir
            .read("consumed", 64)
            .map_err(io::Error::other)?
            .is_some()
        {
            return Err(invalid());
        }
        guard(StorageAction::Read)?;
        lab_traffic::check_available(&network, &operation, available, request)?;
        let mut status = json!({"fragment_source_ready":true,"wire_window":request,
                                "generation":session.generation.to_string()});
        if ui {
            status["scope"] = json!(PROVIDER_SCOPE);
            status["read_grant"] = json!(req.fragment.as_ref().ok_or_else(invalid)?.subject()?);
        }
        if let Some(grant @ ReadGrant::Qualification(_)) = &req.fragment {
            status["quota"] = json!({"policy_limit_bytes":available,
                "grant":grant.subject()?,"profile_sha256":digest});
        }
        println!("{status}");
        return Ok(());
    }
    if campaign || ui {
        guard(StorageAction::Read)?;
        lab_traffic::check_available(&network, &operation, available, request)?;
    }
    let qualification = match &req.fragment {
        Some(read @ ReadGrant::Qualification(grant)) => Some(json!({
            "role":grant.role,"run":grant.run,"generation":session.generation.to_string(),"grant":read.subject()?,
            "profile_sha256":digest,"desktop_sha256":req.fragment_executable,
            "peer":req.pin,"local_identity":lab::digest(&required(&dir,"leaf.der")?),
            "consent":lab::digest(&required(&dir,"memory-consent-v2.json")?),
        })),
        _ => None,
    };
    dir.create("consumed", session.generation.to_string().as_bytes())
        .map_err(io::Error::other)?;
    let mut lease = Lease::take(path, Workload::ModelTransfer)?;
    let result = lease.start_meter().and_then(|()| {
        let (limit, reservation_sha256) = if let Some(scope) = &qualification {
            let write = lab_traffic::reserve_exact_recorded(&network, available, &[(&operation, request)])?;
            let recorded = (|| {
                let row = json!({"schema":1,"scope":scope,"operation":operation,
                    "available":available,"reserved":request,"write":write});
                let bytes = serde_json::to_vec(&row)?;
                dir.create("mt013-quota-reserved.json", &bytes).map_err(io::Error::other)?;
                Ok::<_, io::Error>(lab::digest(&bytes))
            })();
            match recorded {
                Ok(digest) => (request, Some(digest)),
                Err(error) => {
                    // This is before entering storage, including its socket setup.
                    lab_traffic::finish(&network, &operation, 0)?;
                    return Err(error);
                }
            }
        } else if req.fragment.is_some() {
            lab_traffic::reserve_exact(&network, available, &[(&operation, request)])?;
            (request, None)
        } else {
            (lab_traffic::reserve(&network, &operation, available, request)?, None)
        };
        let quota = kvalah_transport::duplex::WireQuota::new(limit)?;
        let mut exporter_binding = None;
        let result = kvalah_memory_lab::storage_observed(
            req.endpoint,
            req.peer,
            req.rendezvous,
            &req.pin,
            &req.protocol,
            (quota.clone(), req.fragment.as_ref()),
            (&mut guard, |value| exporter_binding = Some(value)),
        );
        let (rx, tx) = quota.traffic();
        let actual = rx.checked_add(tx).ok_or_else(invalid)?;
        let (outcome, evidence) = if let Some(scope) = &qualification {
            match lab_traffic::finish_recorded(&network, &operation, actual) {
                Ok(write) => (Ok(()), (|| {
                    let row = json!({"schema":1,"scope":scope,"operation":operation,
                        "reserved":limit,"received":rx,"sent":tx,"storage_ok":result.is_ok(),"write":write});
                    let bytes = serde_json::to_vec(&row)?;
                    dir.create("mt013-quota-settled.json", &bytes).map_err(io::Error::other)?;
                    let receipt = ProviderReceipt {
                        reservation_sha256: reservation_sha256.ok_or_else(invalid)?,
                        settlement_sha256: lab::digest(&bytes),
                        exporter_binding,
                    };
                    let peer = scope["local_identity"].as_str().ok_or_else(invalid)?;
                    let signature = host_quota::sign(&receipt, peer)?;
                    dir.create("mt013-quota-witness.json", &signature).map_err(io::Error::other)
                })()),
                Err(error) => (Err(error), Ok(())),
            }
        } else {
            (lab_traffic::finish(&network, &operation, actual), Ok(()))
        };
        println!(
            "{}",
            json!({"wire_budget":limit,"wire_rx":rx,"wire_tx":tx,
                              "consent_generation":session.generation.to_string(),
                              "settled":outcome.is_ok()})
        );
        if let Err(error) = &evidence {
            eprintln!("provider quota evidence failed: {error}");
        }
        match (result, outcome) {
            (Err(error), Err(settlement)) => Err(io::Error::other(format!(
                "{error}. Traffic settlement: {settlement}"
            ))),
            (Err(error), _) | (_, Err(error)) => Err(error),
            (Ok(()), Ok(())) => evidence,
        }
    });
    // All network I/O and file writes are synchronous. storage has dropped
    // its sockets and store on either result before the meter is stopped.
    lease.quiesced()?;
    result?;
    guard(StorageAction::Setup)?;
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
            traffic_limit_bytes: None,
            fragment: None,
            fragment_executable: None,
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
