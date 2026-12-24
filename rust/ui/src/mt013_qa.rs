//! Opt-in capture of the release Workspace WebView.

mod session;

use dioxus::prelude::*;
use dioxus_desktop::{
    Config, DesktopContext, LogicalSize, WindowBuilder, WorkspaceQaInput, launch::launch,
};
use kvalah_platform::qa_display::{DisplayedQaMarker, QaDisplay, QaMarkerRegion, qpc};
use serde::Serialize;
use std::{
    cell::{Cell, RefCell},
    collections::hash_map::RandomState,
    fs::{self, File, OpenOptions},
    hash::BuildHasher,
    io::{self, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{OnceLock, mpsc},
    time::{Duration, Instant},
};
use tokio::{sync::oneshot, time::timeout};

use session::CaptureSession;

const WINDOW: Duration = Duration::from_secs(10);
const STEP: Duration = Duration::from_millis(250);
const EVENTS: usize = 32;
const FRAME_LIMIT: Duration = Duration::from_millis(230);
const INITIAL_MARKER: u64 = 0x3b68_c45d_d479_1ac2;

static PROFILE: OnceLock<LaunchProfile> = OnceLock::new();

struct LaunchProfile {
    folder: PathBuf,
    session: Option<CaptureSession>,
    stop_probe: bool,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn capture_argument(value: &std::ffi::OsStr) -> io::Result<&str> {
    value
        .to_str()
        .ok_or_else(|| invalid("invalid QA capture argument"))
}

pub(crate) fn launch_if_requested() -> io::Result<()> {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let mode = args.first().and_then(|arg| arg.to_str());
    let stop_probe = mode == Some("--mt013-ui-stop-capture");
    let (output, session) = match (mode, args.as_slice()) {
        (Some("--mt013-ui-calibrate"), [_, output]) => (output, None),
        (
            Some("--mt013-ui-capture" | "--mt013-ui-stop-capture"),
            [_, output, scope, generation, observer, expires],
        ) => {
            let session = CaptureSession::new(
                capture_argument(scope)?,
                capture_argument(generation)?,
                capture_argument(observer)?,
                capture_argument(expires)?,
            )?;
            (output, Some(session))
        }
        (Some("--mt013-ui-calibrate" | "--mt013-ui-capture" | "--mt013-ui-stop-capture"), _) => {
            return Err(invalid(
                "expected a fresh QA directory and the capture scope",
            ));
        }
        _ => return Ok(()),
    };
    let folder = PathBuf::from(output);
    if !folder.is_absolute() {
        return Err(invalid("expected a fresh absolute QA profile directory"));
    }
    fs::create_dir(&folder)?;
    let profile = folder.canonicalize()?;
    let webview = profile.join("webview");
    PROFILE
        .set(LaunchProfile {
            folder: profile,
            session,
            stop_probe,
        })
        .map_err(|_| invalid("QA profile already set"))?;
    let config = Config::new().with_data_directory(webview).with_window(
        WindowBuilder::new()
            .with_title("Kvalah · MT01.3")
            .with_focused(false)
            .with_inner_size(LogicalSize::new(620.0, 500.0)),
    );
    launch(qa_window, vec![], vec![Box::new(config)])
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Edit,
    Panel,
    Scroll,
    Stop,
}

#[derive(Default)]
struct State {
    event: RefCell<Option<Event>>,
    initial_marker_mounted: Cell<bool>,
    controls_mounted: Cell<u32>,
    stop_session: RefCell<Option<String>>,
    stop_error: RefCell<Option<io::Error>>,
}

#[derive(Clone, Copy)]
struct Controls {
    panel: Signal<bool>,
    scroll: Signal<f64>,
    revision: Signal<u32>,
}

#[derive(Clone, Serialize)]
struct Event {
    sequence: usize,
    action: Action,
    marker: String,
    digit: Option<u8>,
    scroll_back: Option<bool>,
    scheduled_qpc: u64,
    ingress_qpc: Option<u64>,
    handler_qpc: Option<u64>,
    dom_qpc: Option<u64>,
    displayed_qpc: Option<u64>,
    #[serde(skip)]
    expected_edit_length: usize,
}

impl State {
    fn edit(&self, text: &str) -> Option<u64> {
        let valid = self.event.borrow().as_ref().is_some_and(|event| {
            event.digit.is_some_and(|digit| {
                text.len() == event.expected_edit_length
                    && text.bytes().last() == Some(b'0' + digit)
            })
        });
        if valid {
            self.handle(Action::Edit)
        } else {
            None
        }
    }

    fn scroll(&self, previous: f64, current: f64) -> Option<u64> {
        let valid = self.event.borrow().as_ref().is_some_and(|event| {
            event.scroll_back.is_some_and(|back| {
                if back {
                    current < previous
                } else {
                    current > previous
                }
            })
        });
        if valid {
            self.handle(Action::Scroll)
        } else {
            None
        }
    }

    fn handle(&self, action: Action) -> Option<u64> {
        let mut event = self.event.borrow_mut();
        let event = event.as_mut()?;
        if event.action != action || event.ingress_qpc.is_none() || event.handler_qpc.is_some() {
            return None;
        }
        let tick = qpc().ok()?.0;
        let marker = u64::from_str_radix(&event.marker, 16).ok()?;
        event.handler_qpc = Some(tick);
        Some(marker)
    }

    fn mounted(&self, marker: u64) {
        if marker == INITIAL_MARKER {
            self.initial_marker_mounted.set(true);
            return;
        }
        if let Some(event) = self.event.borrow_mut().as_mut()
            && event.marker == format!("{marker:016x}")
            && event.handler_qpc.is_some()
        {
            event.dom_qpc = qpc().ok().map(|(tick, _)| tick);
        }
    }

    fn stop(&self) -> Option<u64> {
        let marker = self.handle(Action::Stop)?;
        let result = (|| {
            let profile = PROFILE
                .get()
                .ok_or_else(|| invalid("QA Stop profile is unavailable"))?;
            let scope = profile
                .session
                .as_ref()
                .filter(|_| profile.stop_probe)
                .ok_or_else(|| invalid("QA Stop has no scoped capture"))?;
            let session = self.stop_session.borrow();
            let event = self.event.borrow();
            let event = event
                .as_ref()
                .ok_or_else(|| invalid("QA Stop event was lost"))?;
            publish(
                &profile.folder,
                "UI-STOP-REQUESTED.json",
                &serde_json::json!({
                    "schema":1,"scope":scope.scope,"generation":scope.generation,"session":session.as_deref(),
                    "window_pid":std::process::id(),"ingress_qpc":event.ingress_qpc,
                    "handler_qpc":event.handler_qpc,"marker":event.marker,
                }),
            )
        })();
        if let Err(error) = result {
            self.stop_error.replace(Some(error));
            return None;
        }
        Some(marker)
    }
}

fn qa_window() -> Element {
    let state = use_hook(|| Rc::new(State::default()));
    let desktop = dioxus_desktop::use_window();
    let mut panel = use_signal(|| false);
    let mut marker = use_signal(|| INITIAL_MARKER);
    let mut scroll = use_signal(|| 0.0);
    let revision = use_signal(|| 0);
    let controls = Controls {
        panel,
        scroll,
        revision,
    };
    use_future({
        let state = state.clone();
        move || {
            let state = state.clone();
            let desktop = desktop.clone();
            async move {
                let profile = PROFILE.get().expect("QA launch profile initialized");
                let result = observe(profile, &desktop, &state, controls).await;
                if let Err(error) = result {
                    let mut report = OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .open(profile.folder.join("REFUSAL.txt"));
                    if let Ok(file) = &mut report {
                        let _ = writeln!(file, "{error}");
                    }
                }
                desktop.close();
            }
        }
    });
    let marker_value = marker();
    let marker_label = format!("{marker_value:016x}");
    let edit_state = state.clone();
    let panel_state = state.clone();
    let scroll_state = state.clone();
    let mount_state = state.clone();
    let control_state = state;
    let stop_state = control_state.clone();
    let control_revision = revision();
    rsx! {
        main { style:"font: 16px system-ui; padding: 16px;",
            div {
                id:"mt013-qa-marker",
                key:"{marker_label}",
                "data-mt013-marker":"{marker_label}",
                aria_hidden:"true",
                style:"display:grid;grid-template-columns:repeat(8,3px);grid-template-rows:repeat(8,3px);width:24px;height:24px;",
                onmounted: move |_| mount_state.mounted(marker_value),
                for bit in 0..64 {
                    span { key:"{bit}", style: if marker_value & (1 << bit) != 0 { "background:#fff" } else { "background:#000" } }
                }
            }
            label { r#for:"mt013-qa-edit", "Поле проверки" }
            input { id:"mt013-qa-edit", key:"edit-{control_revision}", autocomplete:"off",
                onmounted: move |_| control_state.controls_mounted.set(control_revision),
                oninput: move |event| {
                    if let Some(next) = edit_state.edit(&event.value()) {
                        marker.set(next);
                    }
                },
            }
            button { id:"mt013-qa-panel", r#type:"button",
                onclick: move |_| {
                    if let Some(next) = panel_state.handle(Action::Panel) {
                        let current = panel();
                        panel.set(!current);
                        marker.set(next);
                    }
                },
                "Панель"
            }
            if panel() { div { style:"height:24px", "Панель открыта" } }
            if PROFILE.get().is_some_and(|profile| profile.stop_probe) {
                button { id:"mt013-qa-stop", r#type:"button",
                    onclick: move |_| {
                        if let Some(next) = stop_state.stop() {
                            marker.set(next);
                        }
                    },
                    "Остановить"
                }
            }
            div { id:"mt013-qa-scroll", key:"scroll-{control_revision}", style:"height:180px;overflow:auto;scroll-behavior:auto;",
                onscroll: move |event| {
                    let now = event.scroll_top();
                    let old = scroll();
                    scroll.set(now);
                    if let Some(next) = scroll_state.scroll(old, now) {
                        marker.set(next);
                    }
                },
                for row in 1..=28 {
                    p { key:"{row}", "Строка {row}" }
                }
            }
        }
    }
}

struct DisplayRequest {
    marker: u64,
    ingress: u64,
    result: oneshot::Sender<io::Result<DisplayedQaMarker>>,
}

fn observe_frames(
    requests: mpsc::Receiver<DisplayRequest>,
    started: oneshot::Sender<io::Result<()>>,
    window: usize,
    region: QaMarkerRegion,
) {
    let display = match QaDisplay::open(window, region) {
        Ok(display) => display,
        Err(error) => {
            let _ = started.send(Err(error));
            return;
        }
    };
    if started.send(Ok(())).is_err() {
        return;
    }
    let mut display = display;
    for request in requests {
        let sent = Instant::now();
        let result = loop {
            match display.poll(request.marker, request.ingress) {
                Ok(Some(frame)) if frame.pattern == request.marker => break Ok(frame),
                Err(error) => break Err(error),
                _ if sent.elapsed() >= FRAME_LIMIT => {
                    break Err(invalid("no matching displayed QA frame"));
                }
                _ => std::thread::sleep(Duration::from_millis(2)),
            }
        };
        let _ = request.result.send(result);
    }
}

async fn observe(
    profile: &LaunchProfile,
    desktop: &DesktopContext,
    state: &State,
    controls: Controls,
) -> io::Result<()> {
    timeout(Duration::from_secs(3), async {
        while !state.initial_marker_mounted.get() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(io::Error::other)?;
    let bounds = timeout(Duration::from_secs(1), desktop.workspace_qa_marker_bounds())
        .await
        .map_err(io::Error::other)??;
    let scale = desktop.window.scale_factor();
    if !(1.0..=4.0).contains(&scale) {
        return Err(invalid("QA marker DPI is outside the supported range"));
    }
    let pixel = |css: f64| (css * scale).round() as i32;
    let left = pixel(bounds.left);
    let top = pixel(bounds.top);
    let side = pixel(bounds.right) - left;
    if pixel(bounds.bottom) - top != side {
        return Err(invalid(
            "QA marker geometry is not square at the current DPI",
        ));
    }
    let (tx, rx) = mpsc::sync_channel(1);
    let (started, ready) = oneshot::channel();
    let window = desktop.workspace_qa_window();
    let worker = std::thread::spawn(move || {
        observe_frames(rx, started, window, QaMarkerRegion { left, top, side })
    });
    let result = async {
        timeout(Duration::from_secs(2), ready)
            .await
            .map_err(io::Error::other)?
            .map_err(io::Error::other)??;
        let mut capture = Capture {
            folder: &profile.folder,
            state,
            desktop,
            display: tx,
            marker_key: RandomState::new(),
            samples: 0,
            edits: 0,
            controls,
        };
        if let Some(session) = &profile.session {
            tokio::time::timeout_at(session.deadline, async {
                if profile.stop_probe {
                    capture.stop_probe(session).await
                } else {
                    capture.qualification(session).await
                }
            })
            .await
            .map_err(|_| invalid("Dioxus qualification capture expired"))?
        } else {
            capture.calibration().await
        }
    }
    .await;
    timeout(Duration::from_secs(2), async {
        while !worker.is_finished() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| invalid("QA display observer did not stop before its deadline"))?;
    worker
        .join()
        .map_err(|_| invalid("QA display observer did not exit cleanly"))?;
    let (member, report) = result?;
    publish(&profile.folder, member, &report)
}

struct WindowStart {
    instant: tokio::time::Instant,
    qpc: u64,
    frequency: u64,
}

impl WindowStart {
    fn sample() -> io::Result<Self> {
        let instant = tokio::time::Instant::now();
        let (qpc, frequency) = qpc()?;
        Ok(Self {
            instant,
            qpc,
            frequency,
        })
    }

    fn at(target: u64, frequency: u64) -> io::Result<Self> {
        let now = Self::sample()?;
        if frequency != now.frequency {
            return Err(invalid("Dioxus capture QPC frequency changed"));
        }
        let remaining = target
            .checked_sub(now.qpc)
            .filter(|ticks| *ticks > 0 && *ticks <= frequency.saturating_mul(2))
            .ok_or_else(|| {
                invalid("Dioxus fixed scoring grid is stale or too far in the future")
            })?;
        let ns = (u128::from(remaining) * 1_000_000_000).div_ceil(u128::from(frequency));
        let offset = Duration::from_nanos(ns.try_into().map_err(io::Error::other)?);
        Ok(Self {
            instant: now.instant + offset,
            qpc: target,
            frequency,
        })
    }

    fn tick(&self, ms: u64) -> io::Result<u64> {
        let offset = u128::from(self.frequency) * u128::from(ms) / 1000;
        self.qpc
            .checked_add(offset.try_into().map_err(io::Error::other)?)
            .ok_or_else(|| invalid("Dioxus capture grid overflowed"))
    }
}

struct Capture<'a> {
    folder: &'a Path,
    state: &'a State,
    desktop: &'a DesktopContext,
    display: mpsc::SyncSender<DisplayRequest>,
    marker_key: RandomState,
    samples: usize,
    edits: usize,
    controls: Controls,
}

#[derive(Serialize)]
struct TraceWindow {
    state: &'static str,
    start_qpc: u64,
    end_qpc: u64,
    events: Vec<TraceEvent>,
}

#[derive(Serialize)]
struct TraceEvent {
    sequence: usize,
    action: Action,
    dom_marker: String,
    displayed_marker: String,
    scheduled_qpc: u64,
    ingress_qpc: u64,
    handler_qpc: u64,
    dom_qpc: u64,
    displayed_qpc: u64,
}

impl Capture<'_> {
    async fn calibration(&mut self) -> io::Result<(&'static str, serde_json::Value)> {
        let start = WindowStart::sample()?;
        publish(
            self.folder,
            "CLOCK.json",
            &serde_json::json!({
                "window_pid":std::process::id(), "qpc_frequency":start.frequency,
                "qpc_zero":start.qpc, "window_ms":10000,"step_ms":250,
            }),
        )?;
        let window = self
            .capture_window("before-load", "EVENTS.ndjson", &start)
            .await?;
        Ok((
            "CALIBRATION.json",
            serde_json::json!({
                "kind":"workspace-dioxus-calibration","mode":"before-load",
                "window_pid":std::process::id(),"qpc_frequency":start.frequency,
                "qpc_zero":start.qpc,"qpc_finished":window.end_qpc,
                "evidence_event_count":window.events.len(),"window_ms":10000,"step_ms":250,
                "load_dispatched":false,"stop_exercised":false
            }),
        ))
    }

    async fn qualification(
        &mut self,
        session: &CaptureSession,
    ) -> io::Result<(&'static str, serde_json::Value)> {
        let before_start = WindowStart::sample()?;
        let frequency = before_start.frequency;
        let before = self
            .capture_window("before", "BEFORE.ndjson", &before_start)
            .await?;
        self.reset_controls().await?;
        let repeat = self
            .capture_window(
                "before-repeat",
                "BEFORE-REPEAT.ndjson",
                &WindowStart::sample()?,
            )
            .await?;
        self.reset_controls().await?;
        publish(
            self.folder,
            "BASELINE-READY.json",
            &serde_json::json!({
                "schema":1,"scope":session.scope,"generation":session.generation,
                "window_pid":std::process::id(),"qpc_frequency":frequency,"qpc_zero":before.start_qpc,
            "before_end_qpc":before.end_qpc,
            "repeat_start_qpc":repeat.start_qpc,
            "end_qpc":repeat.end_qpc,"presented_events":before.events.len() + repeat.events.len(),
            }),
        )?;

        let plan = session.score_window(self.folder, frequency).await?;
        let score_start = WindowStart::at(plan.start_qpc, frequency)?;
        let load = self
            .capture_window("under-load", "UNDER-LOAD.ndjson", &score_start)
            .await?;
        session.wait_finished(self.folder, &plan.session).await?;
        self.reset_controls().await?;
        let after = self
            .capture_window("after", "AFTER.ndjson", &WindowStart::sample()?)
            .await?;
        Ok((
            "ui-window-trace.json",
            serde_json::json!({
                "schema":1,
                "clock":"windows-qpc-dxgi-output",
                "observer_sha256":session.observer,
                "generation":session.generation,
                "session":plan.session,
                "window_pid":std::process::id(),
                "qpc_frequency":frequency,
                "windows":[before, repeat, load, after],
            }),
        ))
    }

    async fn stop_probe(
        &mut self,
        session: &CaptureSession,
    ) -> io::Result<(&'static str, serde_json::Value)> {
        timeout(
            Duration::from_secs(1),
            self.desktop.workspace_qa_stop_ready(),
        )
        .await
        .map_err(io::Error::other)??;
        let (ready, frequency) = qpc()?;
        publish(
            self.folder,
            "STOP-WINDOW-READY.json",
            &serde_json::json!({
                "schema":1,"scope":session.scope,"generation":session.generation,
                "window_pid":std::process::id(),"qpc_frequency":frequency,"ready_qpc":ready,
            }),
        )?;
        let trigger = session.stop_trigger(self.folder, frequency).await?;
        let (ingress, _) = qpc()?;
        if trigger.start_qpc == 0
            || ingress < trigger.start_qpc
            || ingress - trigger.start_qpc > frequency / 2
        {
            return Err(invalid("QA Stop trigger did not reach its window in time"));
        }
        self.state
            .stop_session
            .replace(Some(trigger.session.clone()));
        let event = timeout(
            FRAME_LIMIT,
            self.capture_input((0, Action::Stop, WorkspaceQaInput::Stop), ingress),
        )
        .await
        .map_err(|_| invalid("QA Stop had no independently presented frame"))??;
        Ok((
            "ui-stop-trace.json",
            serde_json::json!({
                "schema":1,"clock":"windows-qpc-dxgi-output","observer_sha256":session.observer,
                "scope":session.scope,"generation":session.generation,"session":trigger.session,
                "window_pid":std::process::id(),"qpc_frequency":frequency,
                "trigger_qpc":trigger.start_qpc,"event":event,
            }),
        ))
    }

    async fn reset_controls(&mut self) -> io::Result<()> {
        let next = (self.controls.revision)()
            .checked_add(1)
            .ok_or_else(|| invalid("Dioxus capture control revision exhausted"))?;
        self.controls.panel.set(false);
        self.controls.scroll.set(0.0);
        self.controls.revision.set(next);
        self.edits = 0;
        timeout(Duration::from_secs(1), async {
            while self.state.controls_mounted.get() != next {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| invalid("Dioxus window controls did not remount between observations"))
    }

    async fn capture_window(
        &mut self,
        state: &'static str,
        member: &'static str,
        start: &WindowStart,
    ) -> io::Result<TraceWindow> {
        let mut raw = File::create_new(self.folder.join(member))?;
        let mut entries = Vec::with_capacity(EVENTS);
        for sequence in 0..EVENTS {
            let scheduled = start.instant + STEP * sequence as u32;
            let scheduled_qpc = start.tick(250 * sequence as u64)?;
            tokio::time::sleep_until(scheduled).await;
            let observed = timeout_at_end(scheduled, self.sample(sequence, scheduled_qpc)).await;
            if let Some(event) = self.state.event.borrow_mut().take() {
                serde_json::to_writer(&mut raw, &event)?;
                raw.write_all(b"\n")?;
                raw.flush()?;
            }
            entries.push(observed?);
        }
        tokio::time::sleep_until(start.instant + WINDOW).await;
        let (end_qpc, frequency) = qpc()?;
        if frequency != start.frequency || end_qpc < start.tick(10_000)? {
            return Err(invalid(
                "Dioxus window clock does not cover its registered duration",
            ));
        }
        raw.sync_all()?;
        Ok(TraceWindow {
            state,
            start_qpc: start.qpc,
            end_qpc,
            events: entries,
        })
    }

    async fn sample(&mut self, sequence: usize, scheduled_qpc: u64) -> io::Result<TraceEvent> {
        let (action, input) = match sequence % 3 {
            0 => {
                let digit = (sequence % 10) as u8;
                self.edits += 1;
                (Action::Edit, WorkspaceQaInput::Edit(digit))
            }
            1 => (Action::Panel, WorkspaceQaInput::Panel),
            _ => {
                let back = sequence % 6 == 5;
                (Action::Scroll, WorkspaceQaInput::Scroll { back })
            }
        };
        self.capture_input((sequence, action, input), scheduled_qpc)
            .await
    }

    async fn capture_input(
        &mut self,
        (sequence, action, input): (usize, Action, WorkspaceQaInput),
        scheduled_qpc: u64,
    ) -> io::Result<TraceEvent> {
        let pattern = self.marker_key.hash_one(self.samples);
        self.samples += 1;
        let (digit, scroll_back) = match &input {
            WorkspaceQaInput::Edit(digit) => (Some(*digit), None),
            WorkspaceQaInput::Scroll { back } => (None, Some(*back)),
            _ => (None, None),
        };
        self.state.event.replace(Some(Event {
            sequence,
            action,
            marker: format!("{pattern:016x}"),
            digit,
            scroll_back,
            scheduled_qpc,
            ingress_qpc: None,
            handler_qpc: None,
            dom_qpc: None,
            displayed_qpc: None,
            expected_edit_length: self.edits,
        }));
        let (reply, shown) = oneshot::channel();
        self.desktop
            .workspace_qa_input(input, || {
                let (actual, _) = qpc()?;
                if let Some(event) = self.state.event.borrow_mut().as_mut() {
                    event.ingress_qpc = Some(actual);
                }
                self.display
                    .try_send(DisplayRequest {
                        marker: pattern,
                        ingress: actual,
                        result: reply,
                    })
                    .map_err(io::Error::other)
            })
            .await?;
        if let Some(error) = self.state.stop_error.borrow_mut().take() {
            return Err(error);
        }
        let frame = shown.await.map_err(io::Error::other)??;
        if let Some(event) = self.state.event.borrow_mut().as_mut() {
            event.displayed_qpc = Some(frame.presented_qpc);
        }
        let dom_marker = self.desktop.workspace_qa_marker_value().await?;
        let displayed_marker = format!("{:016x}", frame.pattern);
        let event = self.state.event.borrow();
        let event = event
            .as_ref()
            .ok_or_else(|| invalid("QA event identity was lost"))?;
        let (Some(ingress), Some(handler), Some(dom)) =
            (event.ingress_qpc, event.handler_qpc, event.dom_qpc)
        else {
            return Err(invalid(
                "QA event has no matching ingress, handler or DOM observation",
            ));
        };
        if event.marker != dom_marker
            || dom_marker != displayed_marker
            || !(scheduled_qpc <= ingress
                && ingress <= handler
                && handler <= dom
                && dom <= frame.presented_qpc)
        {
            return Err(invalid(
                "QA input, handler, DOM and displayed marker do not form one event",
            ));
        }
        Ok(TraceEvent {
            sequence,
            action,
            dom_marker,
            displayed_marker,
            scheduled_qpc,
            ingress_qpc: ingress,
            handler_qpc: handler,
            dom_qpc: dom,
            displayed_qpc: frame.presented_qpc,
        })
    }
}

fn publish(folder: &Path, member: &str, body: &serde_json::Value) -> io::Result<()> {
    let pending = folder.join(format!("{member}.pending"));
    let mut staging = File::create_new(&pending)?;
    serde_json::to_writer_pretty(&mut staging, body)?;
    staging.sync_all()?;
    drop(staging);
    fs::hard_link(&pending, folder.join(member))?;
    fs::remove_file(pending)
}

async fn timeout_at_end<T>(
    scheduled: tokio::time::Instant,
    future: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    tokio::time::timeout_at(scheduled + STEP, future)
        .await
        .map_err(|_| invalid("QA input deadline expired"))?
}
