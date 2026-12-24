//! Native authority for the frozen campaign. The operator report confers no rights.
use super::*;
use crate::memory_evidence;
use crate::memory_evidence::phone_launch;
use kvalah_memory_lab::campaign_evidence::{self, Anchors, Scope, Status};
use kvalah_memory_lab::campaign_readiness::{
    self, Device, EvidenceApproval, Grant, LocalObservation,
};
use kvalah_memory_lab::isolation_chain::IsolationAnchor;
use kvalah_memory_lab::traffic_evidence::ProbeAnchor;
use std::time::{SystemTime, UNIX_EPOCH};

const PEERS: [Role; 3] = [Role::Rog, Role::Mac, Role::S21];
const DOC_LIMIT: u64 = 8 * 1024 * 1024;
const LOCKFILE: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock"));

#[derive(Deserialize)]
struct BuildEvidence {
    cargo_lock: String,
    peer_binaries: BTreeMap<Role, String>,
    peer_pins: BTreeMap<Role, String>,
    android_apk: String,
    android_native: String,
    traffic_probe: Option<ProbeAnchor>,
    isolation_probe: Option<IsolationAnchor>,
    ui_work: Option<kvalah_memory_lab::ui_evidence::work::WorkAnchor>,
    stop_acknowledgements: Option<Vec<kvalah_memory_lab::stop_evidence::AckAnchor>>,
    quality_probe: Option<kvalah_memory_lab::archived_quality::QualityAnchor>,
    compatibility_fragment_sha256: Option<String>,
}

struct Approved {
    approval: EvidenceApproval,
    build: BuildEvidence,
    verifier_pin: String,
    seal_pin: String,
}

impl Approved {
    fn revalidate(&self, authority: &Directory) -> io::Result<()> {
        let (_, verifier_pin, seal_pin) = read_approval(authority, &self.approval.index)?;
        ensure(
            verifier_pin == self.verifier_pin && seal_pin == self.seal_pin,
            "campaign verifier or approval changed during readiness",
        )
    }
}

pub(super) struct BoundGrant<'a> {
    admission: &'a Admission,
    recipe: &'a Spec,
    config: &'a str,
    session: &'a lab::Session,
    generation: String,
    limits: String,
}

impl BoundGrant<'_> {
    pub(super) fn grant(&self) -> Grant<'_> {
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

pub(super) fn bind<'a>(
    admission: &'a Admission,
    recipe: &'a Spec,
    config: &'a str,
    session: &'a lab::Session,
    authority: &Directory,
) -> io::Result<BoundGrant<'a>> {
    ensure(
        session.anchored,
        "protected readiness needs a host-anchored local consent",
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

pub(super) fn now_ms() -> io::Result<u64> {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    u64::try_from(time.as_millis()).map_err(io::Error::other)
}

fn read_approval(
    authority: &Directory,
    index: &str,
) -> io::Result<(EvidenceApproval, String, String)> {
    let (verifier, pin) = memory_evidence::registered_verifier(authority)?;
    let seal = read(
        authority,
        &format!("mt013-evidence-approval-{index}.json"),
        8192,
    )?;
    let proof =
        campaign_readiness::approved_evidence(&seal, &verifier, now_ms()?).map_err(|_| {
            io::Error::other("campaign evidence approval is invalid for the pinned verifier")
        })?;
    Ok((proof, pin, lab::digest(&seal)))
}

/// Keep the admitted approval bound after the brief observation window. This
/// only checks its own trust artifacts and deadline during protected work.
pub(in super::super) fn approval_liveness(
    profile: &Directory,
    authority: &Directory,
    recipe: &Spec,
) -> io::Result<impl Fn() -> io::Result<()> + use<>> {
    let raw = route_bytes(profile, Selection::ScoreFour)?;
    ensure(
        recipe.route_sha256.as_deref() == Some(&lab::digest(&raw)),
        "campaign route changed",
    )?;
    let route: Route = serde_json::from_slice(&raw)?;
    let index = route.full_run_evidence_sha256.ok_or_else(invalid)?;
    let (proof, verifier_pin, seal_pin) = read_approval(authority, &index)?;
    ensure(
        proof.index == index,
        "campaign approval describes another index",
    )?;
    let approval_file = format!("mt013-evidence-approval-{index}.json");
    let remaining = proof
        .expires_ms
        .checked_sub(now_ms()?)
        .ok_or_else(invalid)?;
    let deadline = Instant::now()
        .checked_add(Duration::from_millis(remaining))
        .ok_or_else(invalid)?;
    let authority = authority.try_clone().map_err(io::Error::other)?;
    Ok(move || {
        let (_, current_pin) = memory_evidence::registered_verifier(&authority)?;
        ensure(current_pin == verifier_pin, "campaign verifier was rotated")?;
        file(&authority, &approval_file, &seal_pin, 8192)?;
        let now = now_ms()?;
        ensure(
            Instant::now() < deadline && proof.issued_ms <= now && now < proof.expires_ms,
            "campaign evidence approval is outside its lifetime",
        )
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
    let index: memory_evidence::Index =
        serde_json::from_slice(&file(&evidence, "INDEX.json", pin, 16 * 1024)?)?;
    ensure(
        index.schema == 2,
        "unsupported campaign evidence index schema",
    )?;
    validate_sources(&index.files)?;
    let (approval, verifier_pin, seal_pin) = read_approval(authority, pin)?;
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
    let mut raw_transcripts = BTreeMap::new();
    for role in PEERS {
        let pin = index.files.get(role.name()).ok_or_else(invalid)?;
        let raw = file(
            &evidence,
            &format!("{}.ndjson", role.name()),
            pin,
            DOC_LIMIT,
        )?;
        if review_documents {
            raw_transcripts.insert(role, raw);
        }
    }
    let mut build = build.ok_or_else(invalid)?;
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
            // The registered verifier signed the index binding these build
            // bytes. The offline review receives its anchors independently.
            traffic_probe: build.traffic_probe.take(),
            isolation_probe: build.isolation_probe.take(),
            ui_work: build.ui_work.take(),
            stop_acknowledgements: build.stop_acknowledgements.take(),
            quality_probe: build.quality_probe.take(),
            compatibility_fragment_sha256: build.compatibility_fragment_sha256.take(),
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
        memory_evidence::build::verify(
            &evidence,
            documents.get("build").map(Vec::as_slice),
            &anchors,
        )?;
        require_primary_fragments(&evidence, authority, &documents, &raw_transcripts, &anchors)?;
        memory_evidence::primary_ci(
            &evidence,
            documents.get("ci").map(Vec::as_slice),
            &anchors.scope,
        )?;
        memory_evidence::compatibility::primary(
            &evidence,
            documents.get("compatibility").map(Vec::as_slice),
            &anchors.scope,
        )?;
        memory_evidence::compatibility::primary_fixture(
            &evidence,
            documents.get("compatibility").map(Vec::as_slice),
            anchors.compatibility_fragment_sha256.as_deref(),
        )?;
        memory_evidence::quality::primary(&evidence, authority, &documents, &anchors)?;
        memory_evidence::primary_ui_cuda(&evidence, authority, &documents, &anchors)?;
        memory_evidence::stop_probe::primary_acknowledgements(&evidence, &documents, &anchors)?;
    }
    Ok(Approved {
        approval,
        build,
        verifier_pin,
        seal_pin,
    })
}

fn require_primary_fragments(
    evidence: &Directory,
    authority: &Directory,
    documents: &BTreeMap<String, Vec<u8>>,
    raw_transcripts: &BTreeMap<Role, Vec<u8>>,
    anchors: &Anchors,
) -> io::Result<()> {
    ensure(
        anchors.traffic_probe.is_some(),
        "approved build is missing the primary traffic anchors",
    )?;
    let transcripts = PEERS
        .into_iter()
        .map(|role| {
            let raw = raw_transcripts.get(&role).ok_or_else(|| {
                io::Error::other(format!("campaign traffic {} is missing", role.name()))
            })?;
            memory_evidence::provider_transcript(evidence, role, raw, anchors)
                .map(|verified| (role, verified))
                .map_err(|error| {
                    io::Error::other(format!("campaign traffic {}: {error}", role.name()))
                })
        })
        .collect::<io::Result<BTreeMap<_, _>>>()?;
    memory_evidence::primary_traffic(documents, &transcripts, anchors, authority)
        .map_err(|error| io::Error::other(format!("campaign traffic application: {error}")))?;
    memory_evidence::primary_isolation(evidence, documents, &transcripts, anchors)
        .map_err(|error| io::Error::other(format!("campaign isolation: {error}")))?;
    crate::ownership::lab_traffic::review::primary(evidence, documents, anchors, &transcripts)
        .map_err(|error| io::Error::other(format!("campaign quota: {error}")))
}

pub(in super::super) fn require_static(
    admission: &Admission,
    profile: &Directory,
    authority: &Directory,
) -> io::Result<()> {
    approved(admission, profile, authority, true).map(|_| ())
}

fn verify_current(
    bound: &BoundGrant<'_>,
    authority: &Directory,
    approved: &Approved,
    raw: &[u8],
) -> io::Result<campaign_readiness::MobileStart> {
    let admission = bound.admission;
    let grant = bound.grant();
    let Approved {
        approval, build, ..
    } = approved;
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
    let started = Instant::now();
    let now = now_ms()?;
    let readiness = campaign_readiness::verify_readiness(raw, &grant, approval, devices, now)
        .map_err(|_| {
            io::Error::other(
                "campaign readiness is missing, stale or not signed by its enrolled devices",
            )
        })?;
    approved.revalidate(authority)?;
    recheck_freshness(&readiness, now_ms()?, started.elapsed())?;
    Ok(readiness)
}

fn recheck_freshness(
    readiness: &campaign_readiness::MobileStart,
    now: u64,
    elapsed: Duration,
) -> io::Result<()> {
    if readiness.issued_ms > now
        || now > readiness.fresh_until_ms
        || readiness.fresh_until_ms >= readiness.expires_ms
        || elapsed.as_millis()
            > u128::from(readiness.fresh_until_ms.saturating_sub(readiness.issued_ms))
    {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "campaign readiness expired during verification",
        ));
    }
    Ok(())
}

pub(in super::super) fn prepare_phone(
    admission: &Admission,
    profile: &Directory,
    authority: &Directory,
    recipe: &Spec,
    config: &str,
    session: &lab::Session,
    claim: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let bound = bind(admission, recipe, config, session, authority)?;
    let approval = approved(admission, profile, authority, false)?;
    let peer = admission.route.peers.get(&Role::S21).ok_or_else(invalid)?;
    phone::verify_build(
        authority,
        peer,
        &approval.build.android_apk,
        &approval.build.android_native,
    )?;
    let scope = campaign_readiness::session_scope(&bound.grant(), &approval.approval)?;
    let submitted = phone::prepare_scoped(
        authority,
        peer,
        &recipe.packet.protocol,
        session,
        &scope,
        || {
            approval.revalidate(authority)?;
            claim()
        },
    )?;
    println!(
        "{}",
        json!({"generation": session.generation.to_string(), "scope":scope, "submitted": submitted})
    );
    Ok(())
}

pub(in super::super) fn start_phone(
    admission: &Admission,
    profile: &Directory,
    authority: &Directory,
    recipe: &Spec,
    config: &str,
    session: &lab::Session,
    claim: impl FnOnce() -> io::Result<fs::File>,
) -> io::Result<()> {
    let bound = bind(admission, recipe, config, session, authority)?;
    let approval = approved(admission, profile, authority, false)?;
    let peer = admission.route.peers.get(&Role::S21).ok_or_else(invalid)?;
    phone::verify_build(
        authority,
        peer,
        &approval.build.android_apk,
        &approval.build.android_native,
    )?;
    let connection = Instant::now();
    let handset = phone::prepared_readiness(authority, peer, &recipe.packet.protocol, session)?;
    let management_ms = connection.elapsed().as_millis();
    let observations = read(profile, "session-readiness.json", 65536)?;
    handset.verify_observation(&observations)?;
    let verified_at = Instant::now();
    let proof = verify_current(&bound, authority, &approval, &observations)?;
    let seal = campaign_readiness::issue_mobile_start(&proof, &session.identity)?;
    let transition = claim()?;
    let submission = Instant::now();
    let issued = serde_json::to_vec(&json!({
        "schema":1,"event":"campaign_phone_start_issued","generation":session.generation.to_string(),
        "phone_generation":proof.generation,"scope":proof.scope,"route":admission.route_pin,
        "run":peer.fragment.run(),"approval_sha256":approval.seal_pin,
        "readiness_sha256":lab::digest(&observations),"proof_sha256":lab::digest(&seal),
        "evaluated_at_ms":proof.issued_ms,"fresh_until_ms":proof.fresh_until_ms,
    }))?;
    let deadline = submit_phone_once(
        profile,
        session.generation,
        || {
            approval.revalidate(authority)?;
            recheck_freshness(&proof, now_ms()?, verified_at.elapsed())
        },
        || {
            profile
                .create(phone_launch::ISSUED, &issued)
                .map_err(io::Error::other)?;
            handset.start_campaign(&seal, &proof, &session.identity)
        },
    )?;
    drop(transition);
    let submitted_ms = submission.elapsed().as_millis();
    let listener_observed_ms =
        handset.confirm_listener(deadline, proof.issued_ms, proof.fresh_until_ms)?;
    let listener = json!({
        "schema":1,"event":"campaign_phone_listener_observed","generation":session.generation.to_string(),
        "phone_generation":proof.generation,"scope":proof.scope,"route":admission.route_pin,
        "run":peer.fragment.run(),"listener_confirmed":true,"proof_sha256":lab::digest(&seal),
        "issued_record_sha256":lab::digest(&issued),"listener_observed_ms":listener_observed_ms,
        "ready_check_ms":management_ms,"submit_ms":submitted_ms,
        "submit_to_listener_ms":submission.elapsed().as_millis(),
        "fresh_until_ms":proof.fresh_until_ms,
    });
    profile
        .create(phone_launch::LISTENER, &serde_json::to_vec(&listener)?)
        .map_err(io::Error::other)?;
    println!("{listener}");
    Ok(())
}

fn submit_phone_once<T>(
    profile: &Directory,
    generation: u64,
    current: impl FnOnce() -> io::Result<()>,
    submit: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    current()?;
    profile
        .create(
            "mt013-phone-start-issued",
            generation.to_string().as_bytes(),
        )
        .map_err(io::Error::other)?;
    submit()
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
    let approved = approved(admission, profile, authority, false)?;
    let raw = read(profile, "session-readiness.json", 65536)?;
    verify_current(&bound, authority, &approved, &raw)
}

pub(in super::super) fn require_started(
    admission: &Admission,
    profile: &Directory,
    authority: &Directory,
    recipe: &Spec,
    config: &str,
    session: &lab::Session,
) -> io::Result<Started> {
    let bound = bind(admission, recipe, config, session, authority)?;
    let approved = approved(admission, profile, authority, false)?;
    let raw = read(profile, "session-readiness.json", 65536)?;
    let started = Instant::now();
    let proof = verify_current(&bound, authority, &approved, &raw)?;
    let sources = phone_launch::Sources {
        issued: read(profile, phone_launch::ISSUED, phone_launch::RECORD_LIMIT)?,
        listener: read(profile, phone_launch::LISTENER, phone_launch::RECORD_LIMIT)?,
    };
    let confirmed = phone_launch::verify(
        &sources.issued,
        &sources.listener,
        &bound.generation,
        &admission.route_pin,
    )?;
    let peer = admission.route.peers.get(&Role::S21).ok_or_else(invalid)?;
    let now = now_ms()?;
    confirmed.require_current(&proof, peer.fragment.run(), &approved.seal_pin, &raw, now)?;
    recheck_freshness(&proof, now, started.elapsed())?;
    Ok(Started {
        sources,
        approval: approved,
        proof,
        generation: bound.generation,
        ready_pin: lab::digest(&raw),
        checked_from: started,
    })
}

pub(in super::super) struct Started {
    pub(in super::super) sources: phone_launch::Sources,
    approval: Approved,
    proof: campaign_readiness::MobileStart,
    generation: String,
    ready_pin: String,
    checked_from: Instant,
}

impl Started {
    pub(super) fn recheck(&self, profile: &Directory, authority: &Directory) -> io::Result<()> {
        self.approval.revalidate(authority)?;
        recheck_transfer_window(profile, &self.ready_pin, &self.proof, || {
            Ok((now_ms()?, self.checked_from.elapsed()))
        })
    }

    pub(super) fn record_transfer_admission(
        &self,
        profile: &Directory,
        authority: &Directory,
        capture: &Directory,
        launch_request_sha256: &str,
    ) -> io::Result<()> {
        self.recheck(profile, authority)?;
        let now = now_ms()?;
        let observed_qpc_ns = kvalah_platform::appcontainer::monotonic_ns()?;
        recheck_freshness(&self.proof, now, self.checked_from.elapsed())?;
        let decision = serde_json::to_vec(&json!({
            "schema":1,"event":"campaign_transfer_admission_verified",
            "generation":self.generation,"phone_generation":self.proof.generation,
            "commit":self.approval.approval.commit,"tree":self.approval.approval.tree,
            "index_sha256":self.approval.approval.index,"approval_sha256":self.approval.seal_pin,
            "readiness_sha256":self.ready_pin,"scope":self.proof.scope,
            "launch_request_sha256":launch_request_sha256,
            "observed_qpc_ns":observed_qpc_ns.to_string(),"observed_utc_ms":now,
            "readiness_fresh_until_ms":self.proof.fresh_until_ms,
            "FULL_RUN_ALLOWED":true,"full_run_started":false,
        }))?;
        capture
            .create("campaign-admission.json", &decision)
            .map_err(io::Error::other)?;
        recheck_freshness(&self.proof, now_ms()?, self.checked_from.elapsed())
    }
}

fn recheck_transfer_window(
    profile: &Directory,
    pin: &str,
    proof: &campaign_readiness::MobileStart,
    observe_clock: impl FnOnce() -> io::Result<(u64, Duration)>,
) -> io::Result<()> {
    file(profile, "session-readiness.json", pin, 65536)?;
    let (now, elapsed) = observe_clock()?;
    recheck_freshness(proof, now, elapsed)
}

/// Exposes the scope that devices must sign after host-anchored consent.
/// Provider observations can be obtained without an existing readiness bundle.
pub(in super::super) fn observation_request(
    admission: &Admission,
    profile: &Directory,
    authority: &Directory,
    recipe: &Spec,
    config: &str,
    session: &lab::Session,
) -> io::Result<()> {
    let bound = bind(admission, recipe, config, session, authority)?;
    let grant = bound.grant();
    let approved = approved(admission, profile, authority, false)?;
    let scope = campaign_readiness::session_scope(&grant, &approved.approval)?;
    println!(
        "{}",
        json!({
            "schema": 1,
            "scope": scope,
            "generation": grant.generation,
            "issued_ms": grant.issued.checked_mul(1000).ok_or_else(invalid)?,
            "expires_ms": grant.expires.checked_mul(1000).ok_or_else(invalid)?,
            "plan": admission.campaign_proof()?
        }),
    );
    Ok(())
}

pub(in super::super) fn assemble_readiness(
    admission: &Admission,
    profile: &Directory,
    authority: &Directory,
    recipe: &Spec,
    config: &str,
    session: &lab::Session,
) -> io::Result<()> {
    let bound = bind(admission, recipe, config, session, authority)?;
    let approved = approved(admission, profile, authority, false)?;
    let [msi, rog, mac, s21] =
        Role::ALL.map(|role| read(profile, &format!("readiness-{}.json", role.name()), 8192));
    let raw = campaign_readiness::pack_observations([&msi?, &rog?, &mac?, &s21?])?;
    let name = "session-readiness.json";
    let previous = profile.read(name, 65536).map_err(io::Error::other)?;
    verify_current(&bound, authority, &approved, &raw)?;
    match previous {
        Some(bytes) if bytes != raw => profile.replace_checked(name, &bytes, &raw),
        Some(_) => Ok(()),
        None => profile.create(name, &raw),
    }
    .map_err(io::Error::other)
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
    let approval = approved(admission, profile, authority, false)?.approval;
    let scope = campaign_readiness::session_scope(&bound.grant(), &approval)?;
    sign_msi(&bound, authority, &scope, policy_bytes)
}

pub(super) fn sign_msi(
    bound: &BoundGrant<'_>,
    authority: &Directory,
    scope: &str,
    policy_bytes: u64,
) -> io::Result<()> {
    let grant = bound.grant();
    let bytes = bound
        .admission
        .peer_reservations()?
        .into_values()
        .try_fold(0_u64, |sum, amount| {
            sum.checked_add(amount).ok_or_else(invalid)
        })?;
    let proof = crate::ownership::memory_idle_observation(authority, |fence| {
        ensure(
            duty::clear_under_resource(authority, fence)?,
            "protected readiness requires fully observed duty credit",
        )?;
        let remaining = lab_traffic::remaining(authority, policy_bytes)?;
        campaign_readiness::sign_local_observation(LocalObservation {
            role: Role::Msi,
            scope,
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
    fn transfer_rechecks_the_phone_bound_bundle_after_preparation() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let profile = Directory::open(scratch.path()).map_err(io::Error::other)?;
        let raw = b"original synthetic readiness";
        let name = "session-readiness.json";
        let pin = lab::digest(raw);
        let proof = campaign_readiness::MobileStart {
            scope: "fixture".into(),
            generation: "2".into(),
            read_grant: "fixture".into(),
            issued_ms: 5_000,
            fresh_until_ms: 5_050,
            expires_ms: 50_000,
        };
        let check = |wall, monotonic| {
            recheck_transfer_window(&profile, &pin, &proof, || {
                Ok((wall, Duration::from_millis(monotonic)))
            })
        };
        assert!(check(5_000, 0).is_err());
        profile.create(name, raw).map_err(io::Error::other)?;
        check(5_050, 50)?;
        for (wall, monotonic) in [(5_051, 48), (5_035, 51), (4_999, 2)] {
            assert_eq!(
                check(wall, monotonic).unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
        }
        profile
            .replace(name, b"different readiness")
            .map_err(io::Error::other)?;
        assert!(
            check(5_000, 0)
                .unwrap_err()
                .to_string()
                .contains("digest mismatch")
        );
        Ok(())
    }

    #[test]
    fn phone_claim_rechecks_freshness_and_does_not_retry_an_unknown_submission() -> io::Result<()> {
        use std::cell::Cell;
        let scratch = tempfile::tempdir()?;
        let profile = Directory::open(scratch.path()).map_err(io::Error::other)?;
        let proof = campaign_readiness::MobileStart {
            scope: "fixture".into(),
            generation: "2".into(),
            read_grant: "fixture".into(),
            issued_ms: 1000,
            fresh_until_ms: 1020,
            expires_ms: 1100,
        };
        let sends = Cell::new(0);
        let send = || {
            sends.set(sends.get() + 1);
            Err::<(), _>(io::Error::other("fixture: missing USB acknowledgement"))
        };
        recheck_freshness(&proof, 1020, Duration::from_millis(20))?;
        for (wall, elapsed) in [(999, 0), (1021, 0), (1018, 21)] {
            let check = || recheck_freshness(&proof, wall, Duration::from_millis(elapsed));
            let error = submit_phone_once(&profile, 1, check, send).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        }
        assert_eq!(sends.get(), 0);
        assert!(
            profile
                .read("mt013-phone-start-issued", 64)
                .map_err(io::Error::other)?
                .is_none()
        );
        assert!(submit_phone_once(&profile, 1, || Ok(()), send).is_err());
        assert!(submit_phone_once(&profile, 1, || Ok(()), send).is_err());
        assert_eq!(sends.get(), 1);
        assert_eq!(
            profile
                .read("mt013-phone-start-issued", 64)
                .map_err(io::Error::other)?
                .as_deref(),
            Some(b"1".as_slice())
        );
        Ok(())
    }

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
    fn traffic_summary_does_not_supply_primary_evidence() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let evidence = Directory::open(scratch.path()).map_err(io::Error::other)?;
        let mut anchors = Anchors {
            scope: Scope {
                commit: "a".repeat(40),
                tree: "b".repeat(40),
                desktop: "c".repeat(64),
                helper: "d".repeat(64),
                protocol: campaign_readiness::PROTOCOL_DOCUMENT.into(),
            },
            apk: "e".repeat(64),
            android_native: "f".repeat(64),
            cargo_lock: lab::digest(LOCKFILE),
            peer_binaries: BTreeMap::new(),
            partner_pins: BTreeMap::new(),
            traffic_probe: None,
            isolation_probe: None,
            ui_work: None,
            stop_acknowledgements: None,
            quality_probe: None,
            compatibility_fragment_sha256: None,
        };
        let documents = BTreeMap::from([("traffic".into(), br#"{"rows_scored":3}"#.to_vec())]);
        let raw = BTreeMap::new();
        let missing = require_primary_fragments(&evidence, &evidence, &documents, &raw, &anchors)
            .unwrap_err();
        assert!(missing.to_string().contains("primary traffic anchors"));
        anchors.traffic_probe = Some(ProbeAnchor {
            generation: "1".into(),
            route: "1".repeat(64),
            broker_pin: "2".repeat(64),
            accepted_sha256: "3".repeat(64),
            settlement_sha256: "4".repeat(64),
            timeline_sha256: "5".repeat(64),
            session: "synthetic".into(),
            frame_key: "6".repeat(64),
        });
        let missing_source =
            require_primary_fragments(&evidence, &evidence, &documents, &raw, &anchors)
                .unwrap_err();
        assert!(
            missing_source
                .to_string()
                .contains("traffic rog is missing")
        );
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
        let missing_pin = read_approval(&dir, &index)
            .err()
            .expect("verifier pin absent");
        assert_eq!(missing_pin.kind(), io::ErrorKind::NotFound);
        assert!(
            missing_pin
                .to_string()
                .contains("mt013-evidence-verifier.sha256")
        );
        let pin_file = "mt013-evidence-verifier.sha256";
        dir.create(pin_file, lab::digest(b"another identity").as_bytes())
            .map_err(io::Error::other)?;
        let wrong_pin = read_approval(&dir, &index)
            .err()
            .expect("verifier pin differs");
        assert_eq!(wrong_pin.kind(), io::ErrorKind::PermissionDenied);
        dir.replace(pin_file, lab::digest(b"test fixture").as_bytes())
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
