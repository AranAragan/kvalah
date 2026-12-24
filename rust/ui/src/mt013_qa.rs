//! Opt-in calibration of the release Workspace WebView. Product work is never started here.

use dioxus::prelude::*;
use dioxus_desktop::{
    Config, DesktopContext, LogicalSize, WindowBuilder, WorkspaceQaInput, launch::launch,
};
use kvalah_platform::qa_display::{QaDisplay, QaMarkerRegion, qpc};
use serde::Serialize;
use std::{
    cell::{Cell, RefCell},
    collections::hash_map::RandomState,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    hash::BuildHasher,
    io::{self, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{OnceLock, mpsc},
    time::{Duration, Instant},
};
use tokio::{sync::oneshot, time::timeout};

const WINDOW: Duration = Duration::from_secs(10);
const STEP: Duration = Duration::from_millis(250);
const EVENTS: usize = 32;
const FRAME_LIMIT: Duration = Duration::from_millis(230);
const INITIAL_MARKER: u64 = 0x3b68_c45d_d479_1ac2;

static PROFILE: OnceLock<PathBuf> = OnceLock::new();

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(crate) fn launch_if_requested() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--mt013-ui-calibrate")) {
        return Ok(());
    }
    let [Some(output), None]: [Option<OsString>; 2] = [args.next(), args.next()] else {
        return Err(invalid("expected a fresh absolute QA profile directory"));
    };
    let folder = PathBuf::from(output);
    if !folder.is_absolute() {
        return Err(invalid("expected a fresh absolute QA profile directory"));
    }
    fs::create_dir(&folder)?;
    let profile = folder.canonicalize()?;
    let webview = profile.join("webview");
    PROFILE
        .set(profile)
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
}

#[derive(Default)]
struct State {
    event: RefCell<Option<Event>>,
    initial_marker_mounted: Cell<bool>,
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
}

impl State {
    fn edit(&self, text: &str) -> Option<u64> {
        let valid = self.event.borrow().as_ref().is_some_and(|event| {
            event.digit.is_some_and(|digit| {
                text.len() == event.sequence / 3 + 1 && text.bytes().last() == Some(b'0' + digit)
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
}

fn qa_window() -> Element {
    let state = use_hook(|| Rc::new(State::default()));
    let desktop = dioxus_desktop::use_window();
    let mut panel = use_signal(|| false);
    let mut marker = use_signal(|| INITIAL_MARKER);
    let mut scroll = use_signal(|| 0.0);
    use_future({
        let state = state.clone();
        move || {
            let state = state.clone();
            let desktop = desktop.clone();
            async move {
                let folder = PROFILE.get().expect("QA launch profile initialized");
                let result = calibrate(folder, &desktop, &state).await;
                if let Err(error) = result {
                    let mut report = OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .open(folder.join("REFUSAL.txt"));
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
            input { id:"mt013-qa-edit", autocomplete:"off",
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
            div { id:"mt013-qa-scroll", style:"height:180px;overflow:auto;scroll-behavior:auto;",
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
    result: oneshot::Sender<io::Result<u64>>,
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
                Ok(Some(frame)) if frame.pattern == request.marker => break Ok(frame.presented_qpc),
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

async fn calibrate(folder: &Path, desktop: &DesktopContext, state: &State) -> io::Result<()> {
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
        timeout(Duration::from_secs(2), ready).await.map_err(io::Error::other)?
            .map_err(io::Error::other)??;
        let mut events = OpenOptions::new().create_new(true).write(true).open(folder.join("EVENTS.ndjson"))?;
        let (start_qpc, frequency) = qpc()?;
        let start = tokio::time::Instant::now();
        let header = File::create_new(folder.join("CLOCK.json"))?;
        serde_json::to_writer(&header, &serde_json::json!({
            "window_pid":std::process::id(), "qpc_frequency":frequency,
            "qpc_zero":start_qpc, "window_ms":10000,"step_ms":250,
        }))?;
        let pins = RandomState::new();
        for sequence in 0..EVENTS {
            let scheduled = start + STEP * sequence as u32;
            tokio::time::sleep_until(scheduled).await;
            let scheduled_qpc = start_qpc + frequency * sequence as u64 / 4;
            let pattern = pins.hash_one(sequence);
            let (action, input) = match sequence % 3 {
                0 => (Action::Edit, WorkspaceQaInput::Edit((sequence % 10) as u8)),
                1 => (Action::Panel, WorkspaceQaInput::Panel),
                _ => (Action::Scroll, WorkspaceQaInput::Scroll { back: sequence % 6 == 5 }),
            };
            let (digit, scroll_back) = match &input {
                WorkspaceQaInput::Edit(digit) => (Some(*digit), None),
                WorkspaceQaInput::Scroll { back } => (None, Some(*back)),
                _ => (None, None),
            };
            state.event.replace(Some(Event {
                sequence, action, marker: format!("{pattern:016x}"), digit, scroll_back, scheduled_qpc,
                ingress_qpc: None, handler_qpc: None, dom_qpc: None, displayed_qpc: None,
            }));
            let (reply, shown) = oneshot::channel();
            let exchange = async {
                desktop.workspace_qa_input(input, || {
                    let (actual, _) = qpc()?;
                    if let Some(event) = state.event.borrow_mut().as_mut() {
                        event.ingress_qpc = Some(actual);
                    }
                    tx.try_send(DisplayRequest { marker: pattern, ingress: actual, result: reply })
                        .map_err(io::Error::other)
                }).await?;
                let displayed = shown.await.map_err(io::Error::other)??;
                if let Some(event) = state.event.borrow_mut().as_mut() {
                    event.displayed_qpc = Some(displayed);
                }
                let marker = desktop.workspace_qa_marker_value().await?;
                let event = state.event.borrow();
                let event = event.as_ref().ok_or_else(|| invalid("QA event identity was lost"))?;
                if event.marker != marker || !matches!((event.ingress_qpc, event.handler_qpc, event.dom_qpc),
                    (Some(ingress), Some(handler), Some(dom))
                        if scheduled_qpc <= ingress && ingress <= handler && handler <= dom && dom <= displayed)
                {
                    return Err(invalid("QA input, handler, DOM and displayed marker do not form one event"));
                }
                Ok(())
            };
            let observed = timeout_at_end(scheduled, exchange).await;
            if let Some(event) = state.event.borrow_mut().take() {
                serde_json::to_writer(&mut events, &event)?;
                events.write_all(b"\n")?;
                events.flush()?;
            }
            observed?;
        }
        tokio::time::sleep_until(start + WINDOW).await;
        let (finished, _) = qpc()?;
        Ok::<_, io::Error>(serde_json::json!({
            "kind":"workspace-dioxus-calibration", "mode":"before-load",
            "window_pid":std::process::id(),"qpc_frequency":frequency,
            "qpc_zero":start_qpc,"qpc_finished":finished,
            "evidence_event_count":EVENTS,"window_ms":10000,"step_ms":250,
            "load_dispatched":false,"stop_exercised":false
        }))
    }.await;
    drop(tx);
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
    let report = result?;
    let mut outcome = File::create_new(folder.join("CALIBRATION.json"))?;
    serde_json::to_writer_pretty(&mut outcome, &report)?;
    Ok(())
}

async fn timeout_at_end<T>(
    scheduled: tokio::time::Instant,
    future: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    tokio::time::timeout_at(scheduled + STEP, future)
        .await
        .map_err(|_| invalid("QA input deadline expired"))?
}
