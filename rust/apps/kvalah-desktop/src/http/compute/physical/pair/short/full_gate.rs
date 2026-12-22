//! Native authority for the frozen campaign. The operator report confers no rights.
use super::*;
use kvalah_memory_lab::campaign_evidence::{self, Anchors, Scope, Status};
use kvalah_memory_lab::campaign_readiness::{
    self, Device, EvidenceApproval, Grant, LocalObservation,
};
use std::time::{SystemTime, UNIX_EPOCH};

const PEERS: [Role; 3] = [Role::Rog, Role::Mac, Role::S21];
const DOC_LIMIT: u64 = 8 * 1024 * 1024;
const LOCKFILE: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock"));

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceIndex {
    schema: u8,
    commit: String,
    tree: String,
    desktop: String,
    helper: String,
    #[serde(deserialize_with = "crate::memory_evidence::string_map")]
    files: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct BuildEvidence {
    cargo_lock: String,
    peer_binaries: BTreeMap<Role, String>,
    peer_pins: BTreeMap<Role, String>,
    android_apk: String,
    android_native: String,
}

struct Approved {
    approval: EvidenceApproval,
    build: BuildEvidence,
}

struct BoundGrant<'a> {
    admission: &'a Admission,
    recipe: &'a Spec,
    config: &'a str,
    session: &'a lab::Session,
    generation: String,
    limits: String,
}

impl BoundGrant<'_> {
    fn grant(&self) -> Grant<'_> {
        Grant {
            generation: &self.generation,
            profile: &self.session.binding,
            identity: &self.session.identity,
            consent: &self.session.receipt,
            config: self.config,
            route: &self.admission.route_pin,
            issued: self.session.issued,
            expires: self.session.expires,
            input: &self.recipe.packet.files["rows.json"],
            desktop: &self.admission.route.desktop,
            limits: &self.limits,
        }
    }
}

fn bind<'a>(
    admission: &'a Admission,
    recipe: &'a Spec,
    config: &'a str,
    session: &'a lab::Session,
    authority: &Directory,
) -> io::Result<BoundGrant<'a>> {
    ensure(
        session.anchored,
        "campaign needs a host-anchored local consent",
    )?;
    Ok(BoundGrant {
        admission,
        recipe,
        config,
        session,
        generation: session.generation.to_string(),
        limits: lab::digest(&read(authority, "lab-compute-limits-v1.json", 2048)?),
    })
}

fn read(dir: &Directory, name: &str, max: u64) -> io::Result<Vec<u8>> {
    dir.read(name, max)
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("required campaign file is missing ({name})"),
            )
        })
}

fn file(dir: &Directory, name: &str, pin: &str, max: u64) -> io::Result<Vec<u8>> {
    let raw = read(dir, name, max)?;
    if lab::digest(&raw) != pin {
        return Err(io::Error::other(format!(
            "campaign evidence file digest mismatch ({name})"
        )));
    }
    Ok(raw)
}

fn validate_sources(files: &BTreeMap<String, String>) -> io::Result<()> {
    for name in campaign_readiness::SOURCES
        .into_iter()
        .chain(PEERS.map(Role::name))
    {
        if !files.contains_key(name) {
            return Err(io::Error::other(format!(
                "campaign evidence index omits required source ({name})"
            )));
        }
    }
    ensure(
        files.len() == campaign_readiness::SOURCES.len() + PEERS.len(),
        "campaign evidence index includes an unexpected source",
    )
}

fn read_approval(authority: &Directory, index: &str) -> io::Result<EvidenceApproval> {
    let verifier = read(authority, "mt013-evidence-verifier.der", 2048)?;
    let seal = read(
        authority,
        &format!("mt013-evidence-approval-{index}.json"),
        8192,
    )?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| invalid())?
        .as_millis();
    let now_ms = u64::try_from(now).map_err(|_| invalid())?;
    campaign_readiness::approved_evidence(&seal, &verifier, now_ms).map_err(|_| {
        io::Error::other("campaign evidence approval is invalid for the pinned verifier")
    })
}

fn approved(
    admission: &Admission,
    profile: &Directory,
    authority: &Directory,
    review_documents: bool,
) -> io::Result<Approved> {
    let pin = admission
        .route
        .full_run_evidence_sha256
        .as_deref()
        .ok_or_else(invalid)?;
    let evidence = profile
        .child("full-run-evidence", false)
        .map_err(io::Error::other)?;
    let index: EvidenceIndex =
        serde_json::from_slice(&file(&evidence, "INDEX.json", pin, 16 * 1024)?)?;
    ensure(
        index.schema == 2,
        "unsupported campaign evidence index schema",
    )?;
    validate_sources(&index.files)?;
    let approval = read_approval(authority, pin)?;
    ensure(
        approval.index == pin
            && index.commit == approval.commit
            && index.tree == approval.tree
            && index.desktop == approval.desktop
            && index.desktop == admission.route.desktop
            && index.helper == approval.helper
            && index.helper == admission.route.broker.helper
            && admission
                .route
                .peers
                .values()
                .all(|node| node.helper == index.helper),
        "campaign evidence approval does not bind this source and isolated executable set",
    )?;
    let mut build = None;
    let mut documents = BTreeMap::new();
    for source in campaign_readiness::SOURCES {
        let pin = index.files.get(source).ok_or_else(invalid)?;
        let raw = file(&evidence, &format!("{source}.json"), pin, DOC_LIMIT)?;
        if source == "build" {
            build = Some(serde_json::from_slice::<BuildEvidence>(&raw)?);
        }
        if source == "protocol" {
            ensure(
                pin == campaign_readiness::PROTOCOL_DOCUMENT,
                "campaign protocol changed",
            )?;
        }
        if review_documents {
            documents.insert(source.into(), raw);
        }
    }
    for role in PEERS {
        let pin = index.files.get(role.name()).ok_or_else(invalid)?;
        file(
            &evidence,
            &format!("{}.ndjson", role.name()),
            pin,
            DOC_LIMIT,
        )?;
    }
    let build = build.ok_or_else(invalid)?;
    ensure(
        build.cargo_lock == lab::digest(LOCKFILE)
            && build.peer_binaries.keys().copied().eq(PEERS)
            && build.peer_pins.keys().copied().eq(PEERS)
            && admission
                .route
                .peers
                .iter()
                .all(|(role, node)| build.peer_pins.get(role) == Some(&node.peer))
            && [&build.android_apk, &build.android_native]
                .iter()
                .all(|v| kvalah_transport::parse_certificate_pin(v).is_ok()),
        "campaign dependency, peer or Android image binding changed",
    )?;
    if review_documents {
        let anchors = Anchors {
            scope: Scope {
                commit: index.commit,
                tree: index.tree,
                desktop: index.desktop,
                helper: index.helper,
                protocol: approval.protocol.clone(),
            },
            apk: build.android_apk.clone(),
            android_native: build.android_native.clone(),
            cargo_lock: build.cargo_lock.clone(),
            peer_binaries: build
                .peer_binaries
                .iter()
                .map(|(role, image)| (role.name().into(), image.clone()))
                .collect(),
            partner_pins: build
                .peer_pins
                .iter()
                .map(|(role, pin)| (role.name().into(), pin.clone()))
                .collect(),
            traffic_probe: None,
        };
        let inspection = campaign_evidence::inspect(&anchors, &documents);
        let reasons = inspection
            .sources
            .iter()
            .filter(|document| document.status != Status::SummaryVerified)
            .map(|document| format!("{} ({})", document.source, document.reason))
            .collect::<Vec<_>>();
        if !reasons.is_empty() {
            return Err(io::Error::other(format!(
                "campaign evidence validation: {}",
                reasons.join(", ")
            )));
        }
    }
    Ok(Approved { approval, build })
}

pub(in super::super) fn require_static(
    admission: &Admission,
    profile: &Directory,
    authority: &Directory,
) -> io::Result<()> {
    approved(admission, profile, authority, true).map(|_| ())
}

pub(in super::super) fn require_current(
    admission: &Admission,
    profile: &Directory,
    authority: &Directory,
    recipe: &Spec,
    config: &str,
    session: &lab::Session,
) -> io::Result<campaign_readiness::MobileStart> {
    let bound = bind(admission, recipe, config, session, authority)?;
    let grant = bound.grant();
    let Approved { approval, build } = approved(admission, profile, authority, false)?;
    let mobile = admission.route.peers.get(&Role::S21).ok_or_else(invalid)?;
    phone::verify_build(authority, mobile, &build.android_apk, &build.android_native)?;
    let grants = admission.read_grant_subjects()?;
    let mut planned = 0u64;
    let mut devices = BTreeMap::new();
    for (role, wire) in admission.peer_reservations()? {
        let peer = &admission.route.peers[&role];
        planned = planned.checked_add(wire).ok_or_else(invalid)?;
        devices.insert(
            role,
            Device {
                pin: &peer.peer,
                binary: &build.peer_binaries[&role],
                planned_bytes: wire,
                read_grant: Some(&grants[&role]),
            },
        );
    }
    devices.insert(
        Role::Msi,
        Device {
            pin: grant.identity,
            binary: grant.desktop,
            planned_bytes: planned,
            read_grant: None,
        },
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| invalid())?
        .as_millis();
    campaign_readiness::verify_readiness(
        &read(profile, "session-readiness.json", 65536)?,
        &grant,
        &approval,
        devices,
        u64::try_from(now).map_err(|_| invalid())?,
    )
    .map_err(|_| {
        io::Error::other(
            "campaign readiness is missing, stale or not signed by its enrolled devices",
        )
    })
}

pub(in super::super) fn observe_local(
    admission: &Admission,
    profile: &Directory,
    authority: &Directory,
    recipe: &Spec,
    config: &str,
    session: &lab::Session,
    policy_bytes: u64,
) -> io::Result<()> {
    let bound = bind(admission, recipe, config, session, authority)?;
    let grant = bound.grant();
    let approval = approved(admission, profile, authority, false)?.approval;
    let scope = campaign_readiness::session_scope(&grant, &approval)?;
    let bytes = admission
        .peer_reservations()?
        .into_values()
        .try_fold(0_u64, |sum, amount| {
            sum.checked_add(amount).ok_or_else(invalid)
        })?;
    let proof = crate::ownership::memory_idle_observation(authority, |fence| {
        ensure(
            duty::clear_under_resource(authority, fence)?,
            "campaign requires fully observed duty credit",
        )?;
        let remaining = lab_traffic::remaining(authority, policy_bytes)?;
        campaign_readiness::sign_local_observation(LocalObservation {
            role: Role::Msi,
            scope: &scope,
            generation: grant.generation,
            device: Device {
                pin: grant.identity,
                binary: grant.desktop,
                planned_bytes: bytes,
                read_grant: None,
            },
            expires_ms: grant.expires.checked_mul(1000).ok_or_else(invalid)?,
            remaining_bytes: remaining,
            debt_percent_ms: Some(0),
        })
    })?
    .ok_or_else(invalid)?;
    println!("{}", String::from_utf8(proof).map_err(io::Error::other)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_inventory_rejects_each_omission_and_extra_entry() -> io::Result<()> {
        let files: BTreeMap<_, _> = campaign_readiness::SOURCES
            .into_iter()
            .chain(PEERS.map(Role::name))
            .map(|name| (name.into(), lab::digest(name.as_bytes())))
            .collect();
        validate_sources(&files)?;
        for name in files.keys() {
            let mut changed = files.clone();
            changed.remove(name);
            changed.insert("substitute".into(), lab::digest(b"unrelated"));
            let error = validate_sources(&changed).expect_err("required source must be present");
            assert!(error.to_string().contains(name));
        }
        let mut extra = files;
        extra.insert("extra".into(), lab::digest(b"extra"));
        assert!(validate_sources(&extra).is_err());
        Ok(())
    }

    #[test]
    fn missing_verifier_missing_seal_and_changed_file_fail_separately() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let dir = Directory::open(scratch.path()).map_err(io::Error::other)?;
        let index = lab::digest(b"index");
        let missing_verifier = read_approval(&dir, &index).err().expect("verifier absent");
        assert_eq!(missing_verifier.kind(), io::ErrorKind::NotFound);
        assert!(
            missing_verifier
                .to_string()
                .contains("mt013-evidence-verifier.der")
        );
        dir.create("mt013-evidence-verifier.der", b"test fixture")
            .map_err(io::Error::other)?;
        let missing_seal = read_approval(&dir, &index).err().expect("seal absent");
        assert_eq!(missing_seal.kind(), io::ErrorKind::NotFound);
        assert!(
            missing_seal
                .to_string()
                .contains("mt013-evidence-approval-")
        );
        dir.create("build.json", b"changed")
            .map_err(io::Error::other)?;
        let changed = file(&dir, "build.json", &lab::digest(b"bound"), 2048)
            .expect_err("changed evidence must fail closed");
        assert!(changed.to_string().contains("digest mismatch (build.json)"));
        Ok(())
    }
}
