//! Read-only readiness for the registered UI qualification.
use super::{full_gate, *};
use kvalah_memory_lab::campaign_readiness::{self, Device, UiCandidate};

const PROVIDERS: [Role; 3] = [Role::Rog, Role::Mac, Role::S21];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Build {
    candidate: UiCandidate,
    providers: BTreeMap<Role, String>,
    android_apk: String,
}

fn build(admission: &Admission) -> io::Result<&Build> {
    let candidate = admission.route.ui_readiness.as_ref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "UI route is missing its enrolled build bindings",
        )
    })?;
    ensure(
        admission.plan.selection == Selection::ScoreUiQualificationV1
            && candidate.candidate.helper == admission.route.broker.helper
            && candidate.providers.keys().copied().eq(PROVIDERS)
            && candidate
                .providers
                .values()
                .chain([&candidate.android_apk])
                .all(|digest| kvalah_transport::parse_certificate_pin(digest).is_ok()),
        "UI readiness build differs from the registered qualification route",
    )?;
    Ok(candidate)
}

pub(in super::super) fn request(
    admission: &Admission,
    authority: &Directory,
    recipe: &Spec,
    config: &str,
    session: &lab::Session,
) -> io::Result<()> {
    let candidate = build(admission)?;
    let bound = full_gate::bind(admission, recipe, config, session, authority)?;
    let grant = bound.grant();
    let scope = campaign_readiness::ui_session_scope(&grant, &candidate.candidate)?;
    phone::verify_build(
        authority,
        &admission.route.peers[&Role::S21],
        &candidate.android_apk,
        &candidate.providers[&Role::S21],
    )?;
    println!(
        "{}",
        json!({
            "schema":1,
            "kind":"mt013-ui-qualification-observation-request",
            "scope":scope,
            "generation":grant.generation,
            "issued_ms":grant.issued.checked_mul(1000).ok_or_else(invalid)?,
            "expires_ms":grant.expires.checked_mul(1000).ok_or_else(invalid)?,
            "build":candidate.candidate,
            "planned_wire_bytes":admission.peer_reservations()?,
            "read_grants":admission.read_grant_subjects()?
        })
    );
    Ok(())
}

pub(in super::super) fn observe(
    admission: &Admission,
    authority: &Directory,
    recipe: &Spec,
    config: &str,
    session: &lab::Session,
    policy_bytes: u64,
) -> io::Result<()> {
    let build = build(admission)?;
    let bound = full_gate::bind(admission, recipe, config, session, authority)?;
    let scope = campaign_readiness::ui_session_scope(&bound.grant(), &build.candidate)?;
    full_gate::sign_msi(&bound, authority, &scope, policy_bytes)
}

pub(in super::super) fn review(
    admission: &Admission,
    profile: &Directory,
    authority: &Directory,
    recipe: &Spec,
    config: &str,
    session: &lab::Session,
) -> io::Result<()> {
    let build = build(admission)?;
    let bound = full_gate::bind(admission, recipe, config, session, authority)?;
    let grant = bound.grant();
    let reservations = admission.peer_reservations()?;
    let subjects = admission.read_grant_subjects()?;
    let mut total = 0_u64;
    let mut devices = BTreeMap::new();
    for role in PROVIDERS {
        let planned_bytes = reservations[&role];
        total = total.checked_add(planned_bytes).ok_or_else(invalid)?;
        devices.insert(
            role,
            Device {
                pin: &admission.route.peers[&role].peer,
                binary: &build.providers[&role],
                planned_bytes,
                read_grant: Some(&subjects[&role]),
            },
        );
    }
    devices.insert(
        Role::Msi,
        Device {
            pin: grant.identity,
            binary: grant.desktop,
            planned_bytes: total,
            read_grant: None,
        },
    );
    let [msi, rog, mac, s21] = Role::ALL.map(|role| {
        let name = format!("ui-readiness-{}.json", role.name());
        profile
            .read(&name, 8192)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("missing {name}")))
    });
    let raw = campaign_readiness::pack_observations([&msi?, &rog?, &mac?, &s21?])?;
    let evaluated_at_ms = full_gate::now_ms()?;
    let verified = campaign_readiness::verify_ui_readiness(
        &raw,
        &grant,
        &build.candidate,
        devices,
        evaluated_at_ms,
    )?;
    println!(
        "{}",
        json!({
            "schema":1,
            "kind":"mt013-ui-qualification-readiness",
            "scope":verified.scope,
            "generation":grant.generation,
            "evaluated_at_ms": evaluated_at_ms,
            "readiness_fresh_until_ms":verified.fresh_until_ms,
            "signed_observations_verified":Role::ALL.len(),
            "execution_permitted":false
        })
    );
    Ok(())
}
