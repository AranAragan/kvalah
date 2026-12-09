#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod api;
mod panels;
mod state;
mod theme;
mod ustar;
mod view;
mod wire;

use dioxus::prelude::*;
use dioxus_desktop::{Config, LogicalSize, WindowBuilder, WindowCloseBehaviour, launch::launch};
use serde_json::Value;
use state::State;
use std::{io, path::PathBuf, sync::OnceLock, time::Duration};

struct Options {
    base: PathBuf,
    registered: Option<PathBuf>,
    test_port: Option<u16>,
}

static OPTIONS: OnceLock<Options> = OnceLock::new();

fn options() -> &'static Options {
    OPTIONS.get().expect("launcher initialized")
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

fn arguments() -> io::Result<Option<Options>> {
    let mut args = std::env::args_os().skip(1);
    let mut base = None;
    let mut test_port = None;
    let mut registered = None;
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--version") => {
                println!(
                    "Kvalah Workspace {} · protocol 1",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(None);
            }
            Some("--profile-base") => {
                base = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| io::Error::other("Missing profile path"))?,
                ));
            }
            Some("--registered-profile") => {
                let profile = args.next().map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .ok_or_else(|| io::Error::other("Выберите абсолютный путь к профилю Native Storage."))?;
                if registered.replace(profile).is_some() {
                    return Err(io::Error::other("Можно открыть один зарегистрированный профиль."));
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
            _ => return Err(io::Error::other("Unrecognized Kvalah Workspace option")),
        }
    }
    if test_port.is_some() && base.is_none() {
        return Err(io::Error::other(
            "A disposable profile is required for WebView testing",
        ));
    }
    let base = base.map_or_else(standard_root, Ok)?;
    if !base.is_absolute() {
        return Err(io::Error::other("An absolute profile base is required"));
    }
    std::fs::create_dir_all(&base)?;
    Ok(Some(Options { base, registered, test_port }))
}

fn main() {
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
    let test_port = config.test_port;
    let webview = config.base.join(if config.registered.is_some() {
        "webview-registered"
    } else {
        "webview"
    });
    let _ = OPTIONS.set(config);
    let mut window = Config::new()
        .with_close_behaviour(WindowCloseBehaviour::WindowHides)
        .with_disable_context_menu(!cfg!(debug_assertions))
        .with_window(WindowBuilder::new().with_title("Kvalah")
            .with_inner_size(LogicalSize::new(1220,820)).with_min_inner_size(LogicalSize::new(515,475)))
        .with_custom_head(format!("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><style>{}</style>", include_str!("workspace.css")))
        .with_data_directory(webview);
    if let Some(menu) = workspace_menu() {
        window = window.with_menu(menu);
    }
    if let Some(port) = test_port {
        window = window.with_windows_browser_args(format!(
            "--remote-debugging-address=127.0.0.1 --remote-debugging-port={port}"
        ));
    }
    launch(app, Vec::new(), vec![Box::new(window)]);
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
    application.append(&quit).ok()?;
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
    let mut state = State::use_state();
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
    dioxus_desktop::use_muda_event_handler(move |event| {
        if event.id().as_ref() == "workspace-quit" {
            state.request_exit(window.clone());
        }
    });
    use_future(move || async move {
        let registered = options().registered.is_some();
        let profile = options().registered.clone().unwrap_or_else(|| options().base.join("profile"));
        let launched = tokio::task::spawn_blocking(move || api::start(&profile, registered)).await;
        let connection = match launched {
            Ok(Ok(connection)) => connection,
            Ok(Err(error)) => {
                state.error(error);
                return;
            }
            Err(_) => {
                state.inform("Не удалось запустить локальный Rust-сервис.");
                return;
            }
        };
        let snapshot = connection
            .get::<wire::Session>("/api/workspace/session", &[])
            .await;
        match snapshot {
            Ok(session) if session.protocol == 1 && session.mode == if registered {
                "registered_storage"
            } else {
                "local_chat"
            } => {
                state.session.set(session)
            }
            Ok(_) => {
                state.inform("Версия локального сервиса несовместима с приложением.");
                return;
            }
            Err(error) => {
                state.error(error);
                return;
            }
        }
        state.api.set(Some(connection.clone()));
        state.refresh_catalogue();
        if let Ok(document) = connection.get::<Value>("/api/state", &[]).await {
            if let Some(model) = document["settings"]["model"].as_str() {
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
        state.restore_pending().await;
    });
    rsx! { view::Workspace {} }
}
