//! Readiness and the owned Workspace observer for the registered UI qualification.
use super::{full_gate, *};
use kvalah_memory_lab::campaign_readiness::{self, Device, UiCandidate, UiMobileStart};

pub(in super::super) mod stop_window;
pub(in super::super) mod window;

const PROVIDERS: [Role; 3] = [Role::Rog, Role::Mac, Role::S21];
const FILE_SHARE_READ: u32 = 1;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

pub(in super::super) fn cpu_shares(total: u8) -> io::Result<(u8, u8)> {
    ensure(
        (2..=25).contains(&total),
        "CPU policy cannot cover both the scorer and the QA window",
    )?;
    let observer = (total / 2).min(5);
    Ok((observer, total - observer))
}

pub(in super::super) struct WindowLaunch<'a> {
    pub path: &'a Path,
    pub profile: &'a Directory,
    pub authority: &'a Directory,
    pub recipe: &'a Spec,
    pub config: &'a str,
    pub session: &'a lab::Session,
}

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

pub(in super::super) fn capture_window(
    admission: &Admission,
    launch: WindowLaunch<'_>,
    cpu: u8,
    guard: &dyn Fn() -> io::Result<()>,
) -> io::Result<()> {
    let candidate = build(admission)?;
    let bound = full_gate::bind(
        admission,
        launch.recipe,
        launch.config,
        launch.session,
        launch.authority,
    )?;
    let grant = bound.grant();
    let scope = campaign_readiness::ui_session_scope(&grant, &candidate.candidate)?;
    own_window(
        launch,
        ObserverSpec {
            scope: &scope,
            desktop: grant.desktop,
            image: &candidate.candidate.observer,
            purpose: ObserverPurpose::Scoring,
            cpu,
        },
        guard,
        |_, _| Ok(None),
    )
}

enum ObserverPurpose {
    Scoring,
    Stop,
}

struct ObserverSpec<'a> {
    scope: &'a str,
    desktop: &'a str,
    image: &'a str,
    purpose: ObserverPurpose,
    cpu: u8,
}

fn own_window(
    launch: WindowLaunch<'_>,
    options: ObserverSpec<'_>,
    guard: &dyn Fn() -> io::Result<()>,
    mut relay: impl FnMut(&str, u32) -> io::Result<Option<Instant>>,
) -> io::Result<()> {
    let (stem, command_mode, trace) = match options.purpose {
        ObserverPurpose::Scoring => ("ui-observer", "--mt013-ui-capture", "ui-window-trace.json"),
        ObserverPurpose::Stop => (
            "ui-stop-observer",
            "--mt013-ui-stop-capture",
            "ui-stop-trace.json",
        ),
    };
    let generation = launch.session.generation.to_string();
    let scope = options.scope;
    let cpu = options.cpu;
    let image = launch.path.join("ui-observer.exe");
    let pinned = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&image)?;
    let metadata = pinned.metadata()?;
    ensure(
        image.is_absolute()
            && metadata.is_file()
            && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && fragment::digest_file(&image)? == options.image,
        "Dioxus observer differs from the qualified image",
    )?;
    guard()?;
    let name = format!("{stem}-{generation}");
    ensure(
        !launch.path.join(&name).try_exists()?,
        "a Dioxus observer directory exists for this generation",
    )?;
    let expiry = launch
        .session
        .expires
        .checked_mul(1000)
        .ok_or_else(invalid)?;
    let request = json!({
        "schema":1, "scope":scope, "generation":generation,
        "expires_ms":expiry, "observer_sha256":options.image,
        "desktop_sha256":options.desktop, "cpu_cap":cpu,
        "coordinator_pid":std::process::id(), "boot_ms":kvalah_platform::kernel_uptime_ms(),
    });
    launch
        .profile
        .create(
            &format!("{name}-request.json"),
            &serde_json::to_vec(&request)?,
        )
        .map_err(io::Error::other)?;
    let mut command = Command::new(&image);
    command
        .arg(command_mode)
        .arg(launch.path.join(&name))
        .args([
            scope,
            generation.as_str(),
            options.image,
            &expiry.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(
            launch
                .profile
                .create_stream(&format!("{name}.stdout"))
                .map_err(io::Error::other)?,
        )
        .stderr(
            launch
                .profile
                .create_stream(&format!("{name}.stderr"))
                .map_err(io::Error::other)?,
        );
    guard()?;
    let mut child = OwnedProcess::spawn_with_cpu_cap(command, cpu)?;
    let mut drained = false;
    let observed = (|| {
        let pid = child.id().ok_or_else(invalid)?;
        let birth = child.process_birth()?;
        let started = json!({
            "schema":1,"scope":scope,"generation":generation,
            "window_pid":pid,"process_birth":birth.to_string(),
            "observer_sha256":options.image,"cpu_cap":cpu,
        });
        launch
            .profile
            .create(
                &format!("{name}-started.json"),
                &serde_json::to_vec(&started)?,
            )
            .map_err(io::Error::other)?;
        let mut stopped = None;
        loop {
            if let Some(exit) = child.try_wait()? {
                child.drain_after_exit(Duration::from_secs(5))?;
                drained = true;
                let terminal = json!({
                    "schema":1,"scope":scope,"generation":generation,"window_pid":pid,
                    "exit":exit.code(),"tree_empty":true,"boot_ms":kvalah_platform::kernel_uptime_ms()
                });
                launch
                    .profile
                    .create(
                        &format!("{name}-terminal.json"),
                        &serde_json::to_vec(&terminal)?,
                    )
                    .map_err(io::Error::other)?;
                ensure(exit.success(), "Dioxus observer exited with an error")?;
                let observation = launch
                    .profile
                    .child(&name, false)
                    .map_err(io::Error::other)?;
                ensure(
                    observation
                        .read(trace, 256 * 1024)
                        .map_err(io::Error::other)?
                        .is_some(),
                    "Dioxus observer exited before completing its scoped trace",
                )?;
                return Ok(());
            }
            if let Some(deadline) = stopped {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Dioxus Stop presentation did not drain",
                    ));
                }
            } else {
                guard()?;
                stopped = relay(&name, pid)?;
            }
            thread::sleep(Duration::from_millis(25));
        }
    })();
    match observed {
        Ok(()) => Ok(()),
        Err(error) => {
            if !drained && let Err(cleanup) = child.terminate() {
                return Err(io::Error::other(format!(
                    "{error}. Dioxus observer Job cleanup: {cleanup}"
                )));
            }
            Err(error)
        }
    }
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

pub(in super::super) fn prepare_phone(
    admission: &Admission,
    launch: WindowLaunch<'_>,
    claim: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let candidate = build(admission)?;
    let bound = full_gate::bind(
        admission,
        launch.recipe,
        launch.config,
        launch.session,
        launch.authority,
    )?;
    let grant = bound.grant();
    let scope = campaign_readiness::ui_session_scope(&grant, &candidate.candidate)?;
    let peer = &admission.route.peers[&Role::S21];
    phone::verify_build(
        launch.authority,
        peer,
        &candidate.android_apk,
        &candidate.providers[&Role::S21],
    )?;
    window::verify_baselines(
        &launch,
        &scope,
        grant.generation,
        &candidate.candidate.observer,
    )?;
    let submitted = phone::prepare_scoped(
        launch.authority,
        peer,
        &launch.recipe.packet.protocol,
        launch.session,
        &scope,
        claim,
    )?;
    println!(
        "{}",
        json!({
            "schema":1, "generation":grant.generation, "scope":scope,
            "prepare_submitted":submitted, "existing_observation":!submitted,
            "execution_permitted":false,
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

pub(in super::super) fn active_window(
    admission: &Admission,
    launch: &WindowLaunch<'_>,
) -> io::Result<window::LiveWindow> {
    let build = build(admission)?;
    let bound = full_gate::bind(
        admission,
        launch.recipe,
        launch.config,
        launch.session,
        launch.authority,
    )?;
    let grant = bound.grant();
    let scope = campaign_readiness::ui_session_scope(&grant, &build.candidate)?;
    window::verify_baselines(launch, &scope, grant.generation, &build.candidate.observer)
}

pub(in super::super) fn start_phone(
    admission: &Admission,
    launch: &WindowLaunch<'_>,
    check_current: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let build = build(admission)?;
    let peer = &admission.route.peers[&Role::S21];
    phone::verify_build(
        launch.authority,
        peer,
        &build.android_apk,
        &build.providers[&Role::S21],
    )?;
    let handset = phone::prepared_readiness(
        launch.authority,
        peer,
        &launch.recipe.packet.protocol,
        launch.session,
    )?;
    let proof = verify_current(admission, launch, Some(&handset))?;
    let seal = campaign_readiness::issue_ui_mobile_start(&proof, &launch.session.identity)?;
    check_current()?;
    let claim = serde_json::to_vec(&json!({
        "schema":1,"scope":proof.scope,"generation":launch.session.generation.to_string(),
        "phone_generation":proof.generation,"commit":build.candidate.commit,
        "tree":build.candidate.tree,"registration":ui_qualification::REGISTERED_ADDENDUM,
        "issued_ms":proof.issued_ms,"fresh_until_ms":proof.fresh_until_ms,
    }))?;
    launch
        .authority
        .create(
            &format!(
                "mt013-ui-attempt-{}.json",
                ui_qualification::REGISTERED_ADDENDUM
            ),
            &claim,
        )
        .map_err(io::Error::other)?;
    launch
        .profile
        .create(
            "mt013-phone-start-issued",
            launch.session.generation.to_string().as_bytes(),
        )
        .map_err(io::Error::other)?;
    check_current()?;
    let deadline = handset.start(&seal, &proof, &launch.session.identity)?;
    handset
        .confirm_listener(deadline, proof.issued_ms, proof.fresh_until_ms)
        .map(|_| ())
}

pub(in super::super) fn review(admission: &Admission, launch: &WindowLaunch<'_>) -> io::Result<()> {
    let verified = current(admission, launch)?;
    println!(
        "{}",
        json!({
            "schema":1, "kind":"mt013-ui-qualification-readiness",
            "scope":verified.scope, "generation":launch.session.generation.to_string(),
            "evaluated_at_ms":verified.issued_ms, "readiness_fresh_until_ms":verified.fresh_until_ms,
            "signed_observations_verified":Role::ALL.len(), "execution_permitted":false
        })
    );
    Ok(())
}

pub(in super::super) fn current(
    admission: &Admission,
    launch: &WindowLaunch<'_>,
) -> io::Result<UiMobileStart> {
    verify_current(admission, launch, None)
}

fn verify_current(
    admission: &Admission,
    launch: &WindowLaunch<'_>,
    handset: Option<&phone::PreparedPhone>,
) -> io::Result<UiMobileStart> {
    let build = build(admission)?;
    let bound = full_gate::bind(
        admission,
        launch.recipe,
        launch.config,
        launch.session,
        launch.authority,
    )?;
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
        launch
            .profile
            .read(&name, 8192)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("missing {name}")))
    });
    let raw = campaign_readiness::pack_observations([&msi?, &rog?, &mac?, &s21?])?;
    if let Some(handset) = handset {
        handset.verify_observation(&raw)?;
    }
    campaign_readiness::verify_ui_readiness(
        &raw,
        &grant,
        &build.candidate,
        devices,
        full_gate::now_ms()?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observer_and_scorer_share_the_existing_cpu_limit() -> io::Result<()> {
        assert!(cpu_shares(1).is_err());
        for total in 2..=25 {
            let (observer, scorer) = cpu_shares(total)?;
            assert!((1..=5).contains(&observer));
            assert!(scorer > 0);
            assert_eq!(observer + scorer, total);
        }
        assert!(cpu_shares(26).is_err());
        Ok(())
    }
}
