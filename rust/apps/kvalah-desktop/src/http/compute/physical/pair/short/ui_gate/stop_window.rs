//! Stop issued by the real QA window during a separate protected short job.
use super::*;

const READY: &str = "STOP-WINDOW-READY.json";
const TRIGGER: &str = "STOP-TRIGGER.json";
const REQUEST: &str = "UI-STOP-REQUESTED.json";
const ACK: &str = "UI-STOP-NATIVE.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ready {
    schema: u8,
    scope: String,
    generation: String,
    window_pid: u32,
    qpc_frequency: u64,
    ready_qpc: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    schema: u8,
    scope: String,
    generation: String,
    session: String,
    window_pid: u32,
    ingress_qpc: u64,
    handler_qpc: u64,
    marker: String,
}

pub(in super::super::super) fn name(generation: u64) -> String {
    format!("ui-stop-observer-{generation}")
}

fn binding(admission: &Admission, launch: &WindowLaunch<'_>) -> io::Result<(String, String)> {
    let build = admission.route.ui_readiness.as_ref().ok_or_else(invalid)?;
    let bound = full_gate::bind(
        admission,
        launch.recipe,
        launch.config,
        launch.session,
        launch.authority,
    )?;
    let grant = bound.grant();
    ensure(
        admission.plan.selection == Selection::ScoreShort
            && build.candidate.helper == admission.route.broker.helper
            && kvalah_transport::parse_certificate_pin(&build.candidate.observer).is_ok(),
        "Dioxus Stop requires its dedicated frozen [0] profile and pinned observer",
    )?;
    let raw = serde_json::to_vec(&json!({
        "kind":"mt013-dioxus-stop",
        "registration":ui_qualification::REGISTERED_ADDENDUM,
        "generation":grant.generation,"consent":launch.session.receipt,
        "config":launch.config,"route":grant.route,
        "desktop":grant.desktop,"observer":build.candidate.observer,
    }))?;
    Ok((lab::digest(&raw), build.candidate.observer.clone()))
}

pub(in super::super::super) fn observe(
    admission: &Admission,
    launch: WindowLaunch<'_>,
    cpu: u8,
    guard: &dyn Fn() -> io::Result<()>,
    mut stop: impl FnMut() -> io::Result<Value>,
) -> io::Result<()> {
    let (scope, image) = binding(admission, &launch)?;
    let path = launch.path;
    let profile = launch.profile;
    let generation = launch.session.generation.to_string();
    let desktop = admission.route.desktop.as_str();
    own_window(
        launch,
        ObserverSpec {
            scope: &scope,
            desktop,
            image: &image,
            purpose: ObserverPurpose::Stop,
            cpu,
        },
        guard,
        |name, pid| {
            if !path.join(name).try_exists()? {
                return Ok(None);
            }
            let dir = profile.child(name, false).map_err(io::Error::other)?;
            let Some(raw) = dir.read(REQUEST, 4096).map_err(io::Error::other)? else {
                return Ok(None);
            };
            let request: Request = serde_json::from_slice(&raw)?;
            let trigger: Value = serde_json::from_slice(&window::read(&dir, TRIGGER, 4096)?)?;
            let (at, frequency) = appcontainer::performance_counter()?;
            ensure(
                request.schema == 1
                    && request.scope == scope
                    && request.generation == generation
                    && request.window_pid == pid
                    && trigger["scope"] == scope
                    && trigger["generation"] == generation
                    && trigger["session"] == request.session
                    && trigger["window_pid"] == pid
                    && trigger["qpc_frequency"] == frequency
                    && trigger["start_qpc"]
                        .as_u64()
                        .is_some_and(|t| t <= request.ingress_qpc)
                    && request.ingress_qpc <= request.handler_qpc
                    && request.handler_qpc <= at
                    && at - request.handler_qpc <= frequency / 2
                    && request.marker.len() == 16
                    && request
                        .marker
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "Dioxus Stop differs from the current native trigger",
            )?;
            let report = stop()?;
            dir.create(
                ACK,
                &serde_json::to_vec(&json!({
                    "schema":1,"scope":scope,"generation":generation,"session":request.session,
                    "window_pid":pid,"ui_request_sha256":lab::digest(&raw),"native_stop":report,
                }))?,
            )
            .map_err(io::Error::other)?;
            Ok(Some(Instant::now() + Duration::from_secs(1)))
        },
    )
}

pub(in super::super::super) struct Armed {
    dir: Directory,
    ready: Ready,
    cpu: u8,
}

pub(in super::super::super) fn armed(
    admission: &Admission,
    launch: &WindowLaunch<'_>,
) -> io::Result<Armed> {
    let (scope, image) = binding(admission, launch)?;
    let member = name(launch.session.generation);
    let started: window::Started = serde_json::from_slice(&window::read(
        launch.profile,
        &format!("{member}-started.json"),
        4096,
    )?)?;
    let dir = launch
        .profile
        .child(&member, false)
        .map_err(io::Error::other)?;
    let ready: Ready = serde_json::from_slice(&window::read(&dir, READY, 4096)?)?;
    let (at, frequency) = appcontainer::performance_counter()?;
    ensure(
        started.schema == 1
            && ready.schema == 1
            && started.scope == scope
            && ready.scope == scope
            && started.generation == launch.session.generation.to_string()
            && ready.generation == started.generation
            && started.window_pid == ready.window_pid
            && started.observer_sha256 == image
            && ready.qpc_frequency == frequency
            && ready.ready_qpc > 0
            && ready.ready_qpc <= at
            && dir.read(TRIGGER, 4096).map_err(io::Error::other)?.is_none()
            && (1..=5).contains(&started.cpu_cap),
        "Dioxus Stop window belongs to another generation or was used",
    )?;
    kvalah_platform::check_live_job_process(
        started.window_pid,
        started
            .process_birth
            .parse::<u64>()
            .map_err(io::Error::other)?,
        &launch.path.join("ui-observer.exe"),
    )?;
    Ok(Armed {
        dir,
        ready,
        cpu: started.cpu_cap,
    })
}

impl Armed {
    pub(in super::super::super) fn scorer_cpu(&self, total: u8) -> io::Result<u8> {
        let (observer, scorer) = super::cpu_shares(total)?;
        ensure(
            observer == self.cpu,
            "Dioxus Stop observer CPU cap differs from current policy",
        )?;
        Ok(scorer)
    }

    /// Triggered only after the protected scorer's genuine loading frame.
    /// The probe yields no row if the observer fails to deliver Stop.
    pub(in super::super::super) fn trigger(
        self,
        session: &str,
        guard: &dyn Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        guard()?;
        let (at, frequency) = appcontainer::performance_counter()?;
        ensure(
            frequency == self.ready.qpc_frequency,
            "Dioxus Stop window clock changed",
        )?;
        self.dir
            .create(
                TRIGGER,
                &serde_json::to_vec(&json!({
                    "schema":1,"scope":self.ready.scope,"generation":self.ready.generation,
                    "session":session,"window_pid":self.ready.window_pid,
                    "qpc_frequency":frequency,"start_qpc":at,
                }))?,
            )
            .map_err(io::Error::other)?;
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            guard()?;
            thread::sleep(Duration::from_millis(10));
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Dioxus Stop did not reach the protected scorer",
        ))
    }
}
