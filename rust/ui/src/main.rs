#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod api;
#[cfg(all(windows, feature = "mt013-ui-qa"))]
mod mt013_qa;
mod pairs;
mod panels;
mod recovery;
mod state;
mod theme;
mod ustar;
mod view;
mod wire;

use dioxus::prelude::*;
use dioxus_desktop::{Config, LogicalSize, WindowBuilder, WindowCloseBehaviour, launch::launch};
use serde_json::Value;
use state::State;
#[cfg(debug_assertions)]
use std::sync::atomic::{AtomicU8, Ordering};
use std::{io, path::PathBuf, sync::OnceLock, time::Duration};

struct Options {
    pairs: Vec<PathBuf>,
    base: PathBuf,
    registered: Option<PathBuf>,
    test_port: Option<u16>,
    #[cfg(debug_assertions)]
    lab_recovery_failures: AtomicU8,
}

static OPTIONS: OnceLock<Options> = OnceLock::new();

fn options() -> &'static Options {
    OPTIONS.get().expect("launcher initialized")
}

fn fail_lab_recovery_window() -> bool {
    #[cfg(debug_assertions)]
    {
        let counter = &options().lab_recovery_failures;
        let remaining = counter.load(Ordering::Relaxed);
        remaining > 0
            && counter
                .compare_exchange(
                    remaining,
                    remaining - 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

fn standard_root() -> io::Result<PathBuf> {
    if cfg!(windows) {
        return std::env::var_os("LOCALAPPDATA")
            .map(|path| PathBuf::from(path).join("KvalahRustWorkspace"))
            .ok_or_else(|| io::Error::other("LOCALAPPDATA unavailable"));
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("User data folder unavailable"))?;
    if cfg!(target_os = "macos") {
        Ok(home.join("Library/Application Support/KvalahRustWorkspace"))
    } else {
        Ok(std::env::var_os("XDG_DATA_HOME")
            .map_or_else(|| home.join(".local/share"), PathBuf::from)
            .join("kvalah-rust-workspace"))
    }
}

// This only selects the profile format. Desktop authorizes each operation.
fn profile_format(pair: bool, engine: bool) -> bool {
    #[cfg(feature = "lab-engine")]
    {
        pair != engine
    }
    #[cfg(not(feature = "lab-engine"))]
    {
        pair && !engine
    }
}

#[test]
fn launcher_requires_one_supported_enrollment() {
    assert!(profile_format(true, false));
    assert_eq!(profile_format(false, true), cfg!(feature = "lab-engine"));
    assert!(!profile_format(false, false));
    assert!(!profile_format(true, true));
}

fn arguments() -> io::Result<Option<Options>> {
    let mut args = std::env::args_os().skip(1);
    let mut pairs = Vec::new();
    let mut base = None;
    let mut test_port = None;
    let mut registered = None;
    #[cfg(debug_assertions)]
    let mut lab_recovery_failures = 0;
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--version") => {
                println!(
                    "Kvalah Workspace {} · protocol 1",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(None);
            }
            Some("--pair-profile") if cfg!(windows) && pairs.len() < 12 => {
                let root = args
                    .next()
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .ok_or_else(|| io::Error::other("Missing paired profile"))?;
                let path = root.canonicalize()?;
                let regular = |name: &str| -> io::Result<bool> {
                    match std::fs::symlink_metadata(path.join(name)) {
                        Ok(m) if m.is_file() => Ok(true),
                        Ok(_) => Err(io::Error::other("Invalid enrollment file")),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                        Err(e) => Err(e),
                    }
                };
                if !regular(".kvalah-desktop-lab")?
                    || std::fs::read(path.join(".kvalah-desktop-lab"))? != b"kvalah-desktop-lab/1"
                    || !profile_format(regular("pair.json")?, regular("engine02.json")?)
                {
                    return Err(io::Error::other("Pair enrollment required"));
                }
                pairs.push(path);
            }
            Some("--profile-base") => {
                base = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| io::Error::other("Missing profile path"))?,
                ));
            }
            Some("--registered-profile") => {
                let profile = args
                    .next()
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .ok_or_else(|| {
                        io::Error::other("Выберите абсолютный путь к профилю Native Storage.")
                    })?;
                if registered.replace(profile).is_some() {
                    return Err(io::Error::other(
                        "Можно открыть один зарегистрированный профиль.",
                    ));
                }
            }
            Some("--lab-webview-port") if cfg!(debug_assertions) => {
                test_port = args
                    .next()
                    .and_then(|value| value.to_str()?.parse().ok())
                    .filter(|port| *port >= 1024);
                if test_port.is_none() {
                    return Err(io::Error::other("Invalid laboratory loopback port"));
                }
            }
            #[cfg(debug_assertions)]
            Some("--lab-recovery-failures") => {
                lab_recovery_failures = args
                    .next()
                    .and_then(|value| value.to_str()?.parse::<u8>().ok())
                    .filter(|count| (1..=3).contains(count))
                    .ok_or_else(|| {
                        io::Error::other("Invalid number of laboratory window failures")
                    })?;
            }
            _ => return Err(io::Error::other("Unrecognized Kvalah Workspace option")),
        }
    }
    if !pairs.is_empty() && (base.is_none() || registered.is_some()) {
        return Err(io::Error::other(
            "Paired preview requires its own profile base",
        ));
    }
    if test_port.is_some() && base.is_none() {
        return Err(io::Error::other(
            "A disposable profile is required for WebView testing",
        ));
    }
    #[cfg(debug_assertions)]
    if lab_recovery_failures != 0 && (test_port.is_none() || registered.is_some()) {
        return Err(io::Error::other(
            "Window failure injection requires a disposable, unregistered laboratory profile",
        ));
    }
    let base = base.map_or_else(standard_root, Ok)?;
    if !base.is_absolute() {
        return Err(io::Error::other("An absolute profile base is required"));
    }
    std::fs::create_dir_all(&base)?;
    Ok(Some(Options {
        pairs,
        base,
        registered,
        test_port,
        #[cfg(debug_assertions)]
        lab_recovery_failures: AtomicU8::new(lab_recovery_failures),
    }))
}

fn main() {
    #[cfg(all(windows, feature = "mt013-ui-qa"))]
    if let Err(error) = mt013_qa::launch_if_requested() {
        eprintln!("{error}");
        std::process::exit(3);
    }
    let config = match arguments() {
        Ok(Some(config)) => config,
        Ok(None) => return,
        Err(error) => {
            let _ = rfd::MessageDialog::new()
                .set_title("Kvalah")
                .set_description(error.to_string())
                .show();
            return;
        }
    };
    let _ = OPTIONS.set(config);
    launch(app, Vec::new(), vec![Box::new(window_config())]);
}

fn window_config() -> Config {
    let config = options();
    let webview = config.base.join(if config.registered.is_some() {
        "webview-registered"
    } else {
        "webview"
    });
    let mut window = Config::new()
        .with_webview_recovery()
        .with_close_behaviour(WindowCloseBehaviour::ApplicationDecides)
        .with_disable_context_menu(!cfg!(debug_assertions))
        .with_window(WindowBuilder::new().with_title("Kvalah")
            .with_focused(config.test_port.is_none())
            .with_inner_size(LogicalSize::new(1220,820)).with_min_inner_size(LogicalSize::new(515,475)))
        .with_custom_head(format!("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><style>{}</style>", include_str!("workspace.css")))
        .with_data_directory(webview);
    if let Some(menu) = workspace_menu() {
        window = window.with_menu(menu);
    }
    if let Some(port) = config.test_port {
        window = window.with_windows_browser_args(format!(
            "--remote-debugging-address=127.0.0.1 --remote-debugging-port={port}"
        ));
    }
    window
}

fn workspace_menu() -> Option<dioxus_desktop::muda::Menu> {
    use dioxus_desktop::muda::{
        Menu, MenuItem, PredefinedMenuItem, Submenu,
        accelerator::{Accelerator, Code, Modifiers},
    };
    let menu = Menu::new();
    let application = Submenu::new("Kvalah", true);
    let modifier = if cfg!(target_os = "macos") {
        Modifiers::SUPER
    } else {
        Modifiers::CONTROL
    };
    let quit = MenuItem::with_id(
        "workspace-quit",
        "Выйти из Kvalah",
        true,
        Some(Accelerator::new(Some(modifier), Code::KeyQ)),
    );
    let recover = MenuItem::with_id(
        "workspace-recover",
        "Восстановить окно",
        true,
        Some(Accelerator::new(
            Some(modifier | Modifiers::SHIFT),
            Code::KeyR,
        )),
    );
    application.append_items(&[&recover, &quit]).ok()?;
    menu.append(&application).ok()?;
    let edit = Submenu::new("Правка", true);
    edit.append_items(&[
        &PredefinedMenuItem::copy(None),
        &PredefinedMenuItem::paste(None),
        &PredefinedMenuItem::select_all(None),
    ])
    .ok()?;
    menu.append(&edit).ok()?;
    Some(menu)
}

fn app() -> Element {
    let resume = use_hook(try_consume_context::<std::rc::Rc<recovery::Resume>>);
    let mut state = State::use_state(resume.is_some());
    use_context_provider(|| state);
    let window = dioxus_desktop::use_window();
    let closing_window = window.clone();
    dioxus_desktop::use_wry_event_handler(move |event, _| {
        use dioxus_desktop::tao::event::{Event, WindowEvent};
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            window_id,
            ..
        } = event
            && *window_id == closing_window.id()
        {
            state.request_exit(closing_window.clone());
        }
    });
    recovery::use_recovery(state, window.clone(), resume.clone());
    use_future(move || {
        let resume = resume.clone();
        let window = window.clone();
        async move {
            let Some(connection) = (match &resume {
                Some(resume) => resume.restore(state, &window).await,
                None => launch_service(state).await,
            }) else {
                return;
            };
            state.refresh_catalogue();
            if let Ok(document) = connection.get::<Value>("/api/state", &[]).await {
                if resume.is_none()
                    && let Some(model) = document["settings"]["model"].as_str()
                {
                    state.model.set(model.into());
                }
                state.settings.set(document["settings"].clone());
            }
            state.refresh_models();
            for _ in 0..180 {
                tokio::time::sleep(Duration::from_millis(330)).await;
                if matches!(
                    state.catalogue.peek().history.state.as_str(),
                    "ready" | "partial" | "failed"
                ) {
                    break;
                }
                state.refresh_catalogue();
            }
        }
    });
    rsx! { if options().pairs.is_empty(){view::Workspace {}}else{pairs::Console {}} }
}

async fn launch_service(mut state: State) -> Option<api::Api> {
    let registered = options().registered.is_some();
    let profile = options()
        .registered
        .clone()
        .unwrap_or_else(|| options().base.join("profile"));
    let launched = tokio::task::spawn_blocking(move || api::start(&profile, registered)).await;
    let connection = match launched {
        Ok(Ok(connection)) => connection,
        Ok(Err(error)) => {
            state.error(error);
            return None;
        }
        Err(_) => {
            state.inform("Не удалось запустить локальный Rust-сервис.");
            return None;
        }
    };
    let snapshot = connection
        .get::<wire::Session>("/api/workspace/session", &[])
        .await;
    match snapshot {
        Ok(session)
            if session.protocol == 1
                && session.mode
                    == if registered {
                        "registered_storage"
                    } else {
                        "local_chat"
                    } =>
        {
            state.session.set(session)
        }
        Ok(_) => {
            state.inform("Версия локального сервиса несовместима с приложением.");
            return None;
        }
        Err(error) => {
            state.error(error);
            return None;
        }
    }
    if let Ok(document) = connection
        .get::<Value>("/api/workspace/composer-draft", &[])
        .await
        && document["epoch"].as_str() == Some(state.session.peek().epoch.as_str())
    {
        if let Some(draft) = document["draft"].as_str() {
            if !*state.draft_edited.peek() {
                state.draft.set(draft.into());
            }
            state.can_save_draft.set(true);
        } else {
            state.inform("Не удалось открыть сохранённый черновик.");
        }
    }
    state.api.set(Some(connection.clone()));
    state.restore_pending().await;
    Some(connection)
}
