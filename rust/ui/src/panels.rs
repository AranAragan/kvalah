use crate::state::{Page, State};
use dioxus::prelude::*;
use serde_json::{Value, json};

pub fn set_theme(mut state: State, theme: &str) {
    match crate::theme::write(theme) {
        Ok(()) => state.theme.set(theme.into()),
        Err(_) => state.inform("Тема не сохранена."),
    }
}

fn update(mut settings: Signal<Value>, field: &str, value: Value) {
    settings.write()[field] = value;
}

#[component]
pub fn Screen(page: Page) -> Element {
    let state = use_context::<State>();
    rsx! {
        section { class:"page",
            header { class:"page-head",
                div { h2 { "{page.label()}" }
                    p { class:"page-intro",
                        match page {
                            Page::Models => "Модели подключённого провайдера.",
                            Page::Devices => "Подключения и возможности рабочего пространства.",
                            Page::Research => "Доступность вычислений, передачи и доставки результатов.",
                            Page::Settings => "Провайдер, ответы и внешний вид.",
                            Page::Chat => "",
                        }
                    }
                }
                if page==Page::Models {
                    button {class:"secondary",onclick:move |_|state.refresh_models(),"Обновить"}
                }
            }
            match page {
                Page::Models => rsx! { Models {} },
                Page::Devices => rsx! { Devices {} },
                Page::Research => rsx! { Research {} },
                Page::Settings => rsx! { Settings {} },
                Page::Chat => rsx! {},
            }
        }
    }
}

#[component]
fn Models() -> Element {
    let mut state = use_context::<State>();
    let names = state.models.read();
    let error = state.model_error.read();
    let gguf = use_resource(move || async move {
        let api = state.api.read().clone();
        if let Some(api) = api {
            api.get::<Value>("/api/devices/gguf", &[]).await
                .map(|report| report["models"].as_array().cloned().unwrap_or_default())
                .map_err(|error| error.detail)
        } else {
            Ok(Vec::new())
        }
    });
    let local_models = gguf.read();
    rsx! {
        div { class:"cards",
            if let Some(error)=error.as_ref() {
                article {class:"card", h3 {"Провайдер недоступен"} p {"{error}"}
                    button {class:"secondary",onclick:move |_|state.page.set(Page::Settings),"Настройки провайдера"}
                }
            } else if names.is_empty() {
                article {class:"card", h3 {"Каталог моделей"} p {"Провайдер ещё не вернул доступные модели."} }
            }
            for name in names.iter() {
                article {key:"{name}",class:"card",
                    h3 {"{name}"}
                    p {"В каталоге текущего провайдера"}
                    button {class:"secondary",disabled:state.live.read().is_some(),
                        onclick:{let name=name.clone();move |_|{state.model.set(name.clone());state.page.set(Page::Chat);}},
                        "Использовать в чате"}
                }
            }
            article {class:"card",
                h3 {"Файлы GGUF в хранилище профиля"}
                match local_models.as_ref() {
                    Some(Ok(models)) if models.is_empty() => rsx! {p {"В хранилище нет обнаруженных моделей."}},
                    Some(Ok(models)) => rsx! {
                        ul {
                            for (index, model) in models.iter().take(64).enumerate() {
                                li {key:"{index}",
                                    "{model[\"name\"].as_str().unwrap_or_default()} · {gib(model[\"size\"].as_u64().unwrap_or_default())} ГиБ"
                                }
                            }
                        }
                    },
                    Some(Err(_)) => rsx! {p {role:"alert","Хранилище моделей временно недоступно."}},
                    None => rsx! {p {"Ищем модели…"}},
                }
            }
        }
    }
}

#[component]
fn Devices() -> Element {
    let mut state = use_context::<State>();
    let mut observed = use_signal(|| None::<Result<Value, String>>);
    use_future(move || async move {
        if let Some(api) = state.local() {
            let epoch = state.session.peek().epoch.clone();
            let response = api.get("/api/devices", &[]).await.map_err(|error| error.detail);
            if state.session.peek().epoch == epoch {
                observed.set(Some(response));
            }
        }
    });
    let observed = observed.read();
    let devices = observed.as_ref().and_then(|result| result.as_ref().ok()).and_then(|rows| {
        rows["peers"].as_array().or_else(|| rows["devices"].as_array())
    });
    let registered = state.session.read().capabilities.enrollment;
    rsx! {
        div {class:"device-overview",
            article {class:"card device-local",
                h3 {"Это устройство"}
                strong { "{platform_label()}" }
                p { if observed.as_ref().is_some_and(Result::is_ok) {"Локальный сервис на связи"} else {"Ожидаем локальный сервис"} }
            }
            if registered {
                RegisteredWorker { show_controls: true }
            } else {
                article {class:"card",
                    h3 {"Координатор"}
                    p {"В этом окне нет регистрации Worker."}
                    button {class:"secondary",onclick:move |_|state.page.set(Page::Settings),"Открыть существующий профиль"}
                }
            }
            details {class:"card device-details",
                summary {"Удалённые Worker"}
                if let Some(Err(error))=observed.as_ref() {
                    p {role:"alert","{error}"}
                } else if let Some(devices)=devices && !devices.is_empty() {
                    ul {
                        for device in devices.iter().take(64) {
                            li { "{device_name(device)} · {device_status(device)}" }
                        }
                    }
                } else {
                    p {"Рабочее пространство пока не получило список удалённых Worker."}
                }
            }
        }
    }
}

fn platform_label() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "Windows x64",
        ("macos", "aarch64") => "macOS ARM64",
        ("linux", _) => "Linux",
        (os, _) => os,
    }
}

#[component]
fn RegisteredWorker(show_controls: bool) -> Element {
    let state = use_context::<State>();
    let mut status = use_signal(|| None::<Value>);
    let mut stale = use_signal(|| false);
    let mut action_pending = use_signal(|| false);
    let mut action_error = use_signal(|| None::<&'static str>);
    let mut command_generation = use_signal(|| 0u64);
    let caps = state.session.read().capabilities.clone();
    use_future(move || async move {
        loop {
            if let Some(api) = state.local() && !*action_pending.peek() {
                let epoch = state.session.peek().epoch.clone();
                let generation = *command_generation.peek();
                let result = api.get::<Value>("/api/compute/v2/state", &[]).await;
                if generation == *command_generation.peek() && state.session.peek().epoch == epoch {
                    match result {
                        Ok(value) => { status.set(Some(value)); stale.set(false); }
                        Err(_) => stale.set(true),
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });
    let mut update = move |route: &'static str, mut data: Value, expected: Option<Value>| {
        let Some(api) = state.local() else { return };
        if *action_pending.peek() || *stale.peek() { return; }
        let snapshot = status.peek();
        let Some(current) = snapshot.as_ref() else { return };
        let epoch = state.session.peek().epoch.clone();
        let binding = current["control_binding"].clone();
        if binding["epoch"] != epoch || expected.is_some_and(|prior| prior != binding) {
            action_error.set(Some("Состояние Worker обновилось. Проверьте настройки и повторите действие."));
            return;
        }
        data["expected_control"] = binding;
        if let Some(link) = expected_link(current) {
            data["expected_link"] = link;
        }
        drop(snapshot);
        action_pending.set(true);
        action_error.set(None);
        let generation = command_generation.peek().saturating_add(1);
        command_generation.set(generation);
        spawn(async move {
            let change = api.post::<Value>(&format!("/api/compute/v2/{route}"), &data).await;
            let polled = api.get::<Value>("/api/compute/v2/state",&[]).await;
            if generation == *command_generation.peek() {
                if state.session.peek().epoch == epoch {
                    action_error.set(change.err().map(|error| {
                        if error.is("PROFILE_CONTROL_CHANGED") || error.is("PROFILE_CONSENT_CHANGED") {
                            "Состояние Worker обновилось. Проверьте настройки и повторите действие."
                        } else {
                            "Действие не подтверждено. Проверьте состояние Worker."
                        }
                    }));
                    match polled {
                        Ok(value) => { status.set(Some(value)); stale.set(false); }
                        Err(_) => stale.set(true),
                    }
                }
                action_pending.set(false);
            }
        });
    };
    let snapshot = status.read();
    let disabled = *action_pending.read() || *stale.read();
    rsx! {
        div {class:"device-group",
            article {class:"card",h3 {"Соединение с координатором"}
                if *stale.read() { p {role:"status","Показаны последние полученные данные."} }
                if let Some(value) = snapshot.as_ref() {
                    strong { role:"status","{connection_status(value)}" }
                    if let Some(heartbeat)=value["worker"]["last_heartbeat_at_ms"].as_u64() {
                        p {"Подтверждение связи · {age_seconds(heartbeat)} с назад"}
                    }
                    if show_controls && value["feature_enabled"] != true {
                        button {class:"secondary",disabled,
                            onclick:move |_|update("feature",json!({"enabled":true}),None),"Включить Compute"}
                    } else if show_controls && !value["link"].is_null() && value["feature_enabled"] == true {
                        button {class:"secondary",disabled,
                            onclick:move |_|update("link/refresh",json!({}),None),"Обновить связь"}
                    }
                    if let Some(message)=*action_error.read() { p {role:"alert","{message}"} }
                } else {
                    p {role:"status","Ожидаем состояние регистрации."}
                }
            }
            if let Some(value)=snapshot.as_ref() && value["feature_enabled"] == true {
                article {class:"card",
                    h3 {"Доступные роли"}
                    dl {class:"role-list",
                        for (role,label,supported) in [
                            ("storage","Передача данных",caps.storage_transfer),
                            ("evaluation","Оценка",caps.evaluation),
                            ("delivery","Доставка результатов",caps.delivery),
                            ("training","Обучение",caps.training),
                            ("offload","Вычисления для других устройств",caps.remote_execution),
                        ] {
                            div {key:"{role}",dt {"{label}"} dd {"{role_status(&value[\"roles\"][role],supported)}"} }
                        }
                    }
                    if show_controls && caps.storage_transfer
                        && value["roles"]["storage"]["consented"]!=true
                        && value["consent"]["current"]["scopes"]["compute"]!=true
                        && let (Some(authority),Some(terms))=(expected_link(value),
                            value["consent"]["text"]["text_revision"].as_str())
                    {
                        button {class:"primary",disabled,
                            onclick:{
                                let details=storage_consent_details(&authority);
                                let binding=value["control_binding"].clone();
                                let consent=json!({"project_id":authority["project_id"],"text_revision":terms,
                                    "compute":false,"prepare":false,"storage_delivery":true,
                                    "evaluation":value["roles"]["evaluation"]["consented"]==true,
                                    "expected_consent":value["consent"]["current"]});
                                move |_|{
                                    let details=details.clone();
                                    let consent=consent.clone();
                                    let binding=binding.clone();
                                    spawn(async move {
                                        if rfd::AsyncMessageDialog::new().set_title("Разрешение на передачу данных")
                                            .set_description(details).set_buttons(rfd::MessageButtons::YesNo).show().await
                                            == rfd::MessageDialogResult::Yes
                                        {
                                            update("consent/accept",consent,Some(binding));
                                        }
                                    });
                                }
                            },"Разрешить задания передачи"}
                    }
                    if show_controls && !value["consent"]["current"].is_null() {
                        div {class:"row-actions",
                            if value["participation"]!=true {
                                button {class:"secondary",disabled,
                                    onclick:move |_|update("participation",json!({"enabled":true}),None),
                                    "Включить участие"}
                            }
                            button {class:"secondary",disabled,
                                onclick:{
                                    let operation=if value["manual_pause"]==true {"resume"} else {"pause"};
                                    move |_| update(operation,json!({}),None)
                                },
                                if value["manual_pause"]==true {"Возобновить"} else {"Приостановить"}
                            }
                            button {class:"secondary",disabled,
                                onclick:{
                                    let binding=value["control_binding"].clone();
                                    let consent=value["consent"]["current"].clone();
                                    move |_|{
                                        let binding=binding.clone();
                                        let consent=consent.clone();
                                        spawn(async move {
                                            if rfd::AsyncMessageDialog::new().set_title("Отзыв согласия")
                                                .set_description("Остановить участие этого устройства и отозвать доступ к его ресурсам?")
                                                .set_buttons(rfd::MessageButtons::YesNo).show().await
                                                == rfd::MessageDialogResult::Yes
                                            {
                                                update("consent/revoke",json!({"expected_consent":consent}),Some(binding));
                                            }
                                        });
                                    }
                                },"Отозвать согласие"}
                        }
                    }
                }
                LastTransfer { progress: value["worker"]["transfer_progress"].clone() }
                DeviceDiagnostics { snapshot: json!({
                    "link":expected_link(value),
                    "resources":value["worker"]["admission_sensors"],
                    "transfer":value["worker"]["transfer_progress"],
                    "last_error":value["worker"]["last_error"],
                    "migration_boundary":value["migration_boundary"]
                }) }
            }
        }
    }
}

fn connection_status(value: &Value) -> &'static str {
    if value["feature_enabled"] != true {
        "Участие выключено"
    } else if value["link"].is_null() {
        "Worker ожидает регистрации"
    } else if value["manual_pause"] == true {
        "Участие приостановлено"
    } else if value["consent"]["current"].is_null() {
        if consent_revoked(value) { "Согласие отозвано" } else { "Требуется согласие" }
    } else if value["worker"]["connection_ready"] == true {
        "Координатор на связи"
    } else if value["worker"]["last_error"].is_null() {
        "Ожидаем подтверждение связи"
    } else {
        "Worker восстанавливает связь"
    }
}

fn verified_transfer(progress: &Value) -> Option<u64> {
    let total = progress["total_bytes"].as_u64().filter(|bytes| *bytes > 0)?;
    (progress["phase"] == "committed"
        && progress["confirmation"] == "authenticated_coordinator"
        && progress["generation"].as_u64().is_some_and(|generation| generation > 0)
        && progress["durable_bytes"].as_u64() == Some(total)
        && progress["assignment"].as_str().is_some_and(|id| !id.is_empty())
        && progress["artifact_sha256"].as_str().is_some_and(valid_digest))
    .then_some(total)
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn human_bytes(bytes: u64) -> String {
    match bytes {
        n if n >= 1 << 30 => format!("{:.2} ГиБ", n as f64 / (1u64 << 30) as f64),
        n if n >= 1 << 20 => {
            let mib = n as f64 / (1u64 << 20) as f64;
            if n % (1 << 20) == 0 { format!("{mib:.0} МиБ") } else { format!("{mib:.2} МиБ") }
        }
        n if n >= 1 << 10 => format!("{:.1} КиБ", n as f64 / 1024.0),
        n => format!("{n} Б"),
    }
}

#[component]
fn LastTransfer(progress: Value) -> Element {
    let total = progress["total_bytes"].as_u64().unwrap_or_default();
    let durable = progress["durable_bytes"].as_u64().unwrap_or_default().min(total);
    let completed = verified_transfer(&progress);
    rsx! {
        article {class:"card transfer-card",
            h3 {"Последняя передача"}
            if let Some(bytes)=completed {
                strong {class:"transfer-confirmation",role:"status","{human_bytes(bytes)} получено и проверено"}
                p {"Координатор подтвердил завершение."}
                if let Some(elapsed)=progress["measured_wall_ms"].as_u64().filter(|ms|*ms>0) {
                    p {"{elapsed as f64 / 1000.0:.1} с · {human_bytes(bytes.saturating_mul(1000) / elapsed)}/с"}
                }
            } else if total>0 {
                p {role:"status","Подтверждено {human_bytes(durable)} из {human_bytes(total)}"}
                progress {class:"transfer-progress",aria_label:"Подтверждённый объём",value:durable,max:total}
            } else {
                p {"Передач пока нет."}
            }
        }
    }
}

#[component]
fn DeviceDiagnostics(snapshot: Value) -> Element {
    let state = use_context::<State>();
    let copy = serde_json::to_string_pretty(&snapshot).unwrap_or_default();
    let link = &snapshot["link"];
    let transfer = &snapshot["transfer"];
    let migration = &snapshot["migration_boundary"];
    rsx! {
        details {class:"card device-details",
            summary {"Диагностика"}
            dl {class:"diagnostics-list",
                for (label,value) in [
                    ("Устройство",&link["device_id"]),
                    ("Проект",&link["project_id"]),
                    ("Адрес координатора",&link["endpoint"]),
                    ("TLS-отпечаток",&link["fingerprint"]),
                    ("Задание",&transfer["assignment"]),
                    ("SHA-256 файла",&transfer["artifact_sha256"]),
                    ("Ошибка связи",&snapshot["last_error"]),
                    ("Подпись границы переноса",&migration["signature"]),
                ] {
                    if let Some(value)=value.as_str() {
                        dt {key:"{label}","{label}"} dd {"{value}"}
                    }
                }
                if let Some(generation)=transfer["generation"].as_u64().filter(|n|*n>0) {
                    dt {"Поколение задания"} dd {"{generation}"}
                }
                if let Some(ram)=snapshot["resources"]["ram_available_bytes"].as_u64() {
                    dt {"Свободная RAM"} dd {"{gib(ram)} ГиБ"}
                }
                if verified_transfer(transfer).is_some() {
                    dt {"Подтверждение файла"} dd {"Получено от координатора по аутентифицированному соединению"}
                }
            }
            button {class:"secondary", onclick:move |_|copy_diagnostics(state,&copy),"Копировать диагностику"}
        }
    }
}

fn copy_diagnostics(state: State, text: &str) {
    match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)) {
        Ok(()) => state.inform("Скопировано."),
        Err(_) => state.inform("Буфер обмена недоступен."),
    }
}

fn expected_link(value: &Value) -> Option<Value> {
    let link=&value["link"];
    Some(json!({
        "device_id":link["device_id"].as_str()?,
        "project_id":link["project_id"].as_str()?,
        "fingerprint":link["fingerprint"].as_str()?,
        "endpoint":link["endpoint"].as_str()?,
    }))
}

fn storage_consent_details(link: &Value) -> String {
    format!("Координатор сможет поручать получение и проверку файлов. Действующие ограничения ресурсов сохраняются.\n\nПроект {}\n{}\n\nОтпечаток соединения доступен в разделе «Диагностика».",
        link["project_id"].as_str().unwrap_or_default(),
        link["endpoint"].as_str().unwrap_or_default())
}

fn consent_revoked(value: &Value) -> bool {
    value["consent"]["history"].as_array().is_some_and(|history| {
        history.iter().rev().find(|row| row["device_id"]==value["link"]["device_id"]
            && row["project_id"]==value["link"]["project_id"]
            && row["fingerprint"]==value["link"]["fingerprint"])
            .is_some_and(|row| row["revoked_at"].is_u64())
    })
}

fn age_seconds(at: u64) -> u64 {
    let now=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_secs();
    now.saturating_sub(at/1000)
}

fn gib(bytes: u64) -> String {
    format!("{:.2}",bytes as f64 / (1u64<<30) as f64)
}

fn role_status(role: &Value, supported: bool) -> &'static str {
    if !supported {
        "недоступно в этой сборке"
    } else if role["consented"] != true {
        "нет действующего согласия"
    } else if role["ready"] == true {
        "готово"
    } else if role["configured"] != true {
        "требуется настройка"
    } else {
        match role["reason"].as_str() {
            Some("user_active") => "ожидает простоя устройства",
            Some("coordinator_offline") => "ожидает связи с координатором",
            Some("manual_pause") => "приостановлено вручную",
            Some("low_memory" | "memory_pressure" | "memory_warning" | "STORAGE_PAYLOAD_MEMORY") => "мало свободной памяти",
            Some("sensor_unavailable_memory" | "sensor_unavailable_idle" | "sensor_unavailable_game" | "sensor_unavailable_power") => "недоступен системный датчик",
            Some("TRAFFIC_CAP" | "traffic_cap") => "достигнут лимит трафика",
            _ => "допуск пока не подтверждён",
        }
    }
}

fn device_name(value: &Value) -> &str {
    value["name"]
        .as_str()
        .or_else(|| value["label"].as_str())
        .unwrap_or("Устройство")
}

fn device_status(value: &Value) -> &str {
    value["status"].as_str().unwrap_or("Статус недоступен")
}

#[component]
fn Research() -> Element {
    let state = use_context::<State>();
    let caps = state.session.read().capabilities.clone();
    let mut inventory = use_signal(|| None::<Value>);
    let mut reported_error = use_signal(|| None::<String>);
    let mut offline = use_signal(|| false);
    let refresh = move |_| {
        if let Some(api) = state.local() {
            spawn(async move {
                match api.get::<Value>("/api/system/storage", &[]).await {
                    Ok(value) => {
                        inventory.set(Some(value));
                        offline.set(false);
                        reported_error.set(None);
                    }
                    Err(error) => reported_error.set(Some(error.detail)),
                }
            });
        }
    };
    rsx! {
        div {class:"cards",
            if caps.enrollment {
                RegisteredWorker { show_controls: false }
            } else {
                article {class:"card", h3 {"Участие в сети"}
                    p {"Подключите зарегистрированный профиль в настройках, чтобы увидеть доступные роли Worker."}
                }
            }
            article {class:"card", h3 {"Обучение"}
                p {if caps.training {"Доступно по отдельному допуску."} else {"Эта сборка Rust Workspace не принимает задания на обучение."}}
            }
            article {class:"card", h3 {"Хранилище на этом устройстве"}
                if let Some(error)=reported_error.read().as_ref() { p {role:"alert","{error}"} }
                if let Some(report)=inventory.read().as_ref() {
                    p {if *offline.read() {"Офлайн-снимок"} else {"Измеренный снимок"}}
                    pre {class:"thought","{crate::state::prefix(&report.to_string(),3072)}"}
                }
                div {class:"row-actions",
                    button {class:"secondary",onclick:refresh,"Измерить"}
                    button {class:"secondary",disabled:inventory.read().is_none(),onclick:move |_|{
                        let value=inventory.peek().clone();
                        spawn(async move {
                            if let Some(value)=value
                                && let Some(file)=rfd::AsyncFileDialog::new().set_file_name("kvalah-storage.json").save_file().await
                            {
                                let snapshot=json!({"format":"kvalah-workspace-inventory/1","snapshot":value});
                                if std::fs::write(file.path(),snapshot.to_string()).is_err() { state.inform("Снимок не удалось записать."); }
                            }
                        });
                    },"Экспорт"}
                    button {class:"secondary",onclick:move |_|{spawn(async move {
                        use std::io::Read;
                        if let Some(file)=rfd::AsyncFileDialog::new().add_filter("JSON",&["json"]).pick_file().await {
                            let mut bytes=Vec::new();
                            let report=std::fs::File::open(file.path()).and_then(|file|file.take(2<<20).read_to_end(&mut bytes))
                                .ok().and_then(|_|serde_json::from_slice::<Value>(&bytes).ok());
                            match report {
                                Some(report) if report["format"]=="kvalah-workspace-inventory/1" && report["snapshot"].is_object()=>{
                                    inventory.set(Some(report["snapshot"].clone()));offline.set(true);reported_error.set(None);
                                }
                                _=>reported_error.set(Some("Снимок не соответствует формату Kvalah.".into())),
                            }
                        }
                    });},"Открыть снимок"}
                }
            }
        }
    }
}

#[component]
fn Settings() -> Element {
    let mut state = use_context::<State>();
    let window = dioxus_desktop::use_window();
    let configuration = state.settings.read();
    if !configuration.is_object() {
        return rsx! { p {class:"history-message", role:"status","Настройки ещё загружаются."} };
    }
    let mode = configuration["provider"].as_str().unwrap_or("ollama");
    let current_theme = state.theme.read().clone();
    let backend_version = state.session.read().protocol;
    rsx! {
        div {class:"form card",
            label {"Оформление"
                select {class:"select",value:"{current_theme}",
                    onchange:move|event|set_theme(state,&event.value()),
                    option {value:"system","Системное"}
                    option {value:"light","Светлое"}
                    option {value:"dark","Тёмное"}
                }
            }
            InterfaceLanguage {}
            label {"Провайдер"
                select {class:"select",value:mode,onchange:move|event|update(state.settings,"provider",json!(event.value())),
                    option {value:"ollama","Ollama"}
                    option {value:"openai","OpenAI-совместимый"}
                }
            }
            SettingText {label:"URL Ollama",field:"ollamaUrl"}
            SettingText {label:"URL OpenAI",field:"baseUrl"}
            SettingText {label:"Рабочая папка",field:"workspace"}
            SettingNumber {label:"Размер контекста",field:"context"}
            SettingNumber {label:"Максимум шагов агента",field:"maxSteps"}
            SettingNumber {label:"Ожидание ответа, минут",field:"modelResponseTimeoutMinutes"}
            label {"Режим разрешений"
                select {class:"select",value:configuration["approvalMode"].as_str().unwrap_or("ask"),
                    onchange:move|event|update(state.settings,"approvalMode",json!(event.value())),
                    option {value:"ask","Запрашивать"}
                    option {value:"auto","Автоматический"}
                    option {value:"full","Полный"}
                }
            }
            label {"Инструменты"
                select {class:"select",value:configuration["toolMode"].as_str().unwrap_or("auto"),
                    onchange:move|event|update(state.settings,"toolMode",json!(event.value())),
                    option {value:"auto","Автоматически"}
                    option {value:"native","Вызовы инструментов"}
                    option {value:"text","Текстовый режим"}
                }
            }
            label {"Язык ответа"
                select {class:"select",value:configuration["replyLanguage"].as_str().unwrap_or("ui"),
                    onchange:move|event|update(state.settings,"replyLanguage",json!(event.value())),
                    option {value:"ui","Согласно настройке"}
                    option {value:"auto","По запросу"}
                }
            }
            label {"Размышления модели"
                input {r#type:"checkbox", checked:configuration["thinking"]==true,
                    onchange:move|event|update(state.settings,"thinking",json!(event.checked()))}
            }
            ProfilePlan {}
            details { summary {"Память истории"}
                p { "Открытая запись · {state.selected.read().bytes} Б сериализованных данных" }
                if let Some(api)=state.local() {
                    {let (reserved,peak)=api.bulk_metrics();rsx! {
                        p {"Резерв временной операции · {reserved} Б, максимум {peak} Б"}
                    }}
                }
                p {"Фоновые копии Rust и WebView измеряются отдельно."}
            }
            div {class:"row-actions",
                button {class:"primary", onclick:move |_|{
                    let Some(api)=state.local() else { return; };
                    let mut input=state.settings.peek().clone();
                    input["model"]=json!(state.model.peek().as_str());
                    spawn(async move {
                        match api.post("/api/settings",&input).await {
                            Ok(configuration)=>{state.settings.set(configuration);state.refresh_models();state.inform("Настройки сохранены.");}
                            Err(error)=>state.error(error),
                        }
                    });
                },"Сохранить настройки"}
                span {class:"label-local","Протокол {backend_version}"}
                button {class:"secondary",disabled:*state.closing.read(),
                    onclick:move |_|state.request_exit(window.clone()),"Выйти"}
            }
        }
    }
}

#[derive(serde::Deserialize)]
struct ProfileAssessment {
    kind: String,
    writer: String,
    credential: String,
    verify_path: Option<std::path::PathBuf>,
    handoff: ProfileHandoff,
    registration: String,
    storage_consent: Option<bool>,
    evaluation_consent: Option<bool>,
    paused: Option<bool>,
    node_cutover: Option<Value>,
}

#[derive(serde::Deserialize)]
struct ProfileHandoff {
    record_present: bool,
    binding_verified: bool,
    preparation_pending: bool,
    verification: Option<String>,
}

#[derive(serde::Deserialize)]
struct ProfileVerification {
    credential_open_verified: bool,
    service_open_ready: bool,
    error: Option<String>,
}

#[component]
fn ProfilePlan() -> Element {
    let state = use_context::<State>();
    let mut report = use_signal(|| None::<ProfileAssessment>);
    let mut verified = use_signal(|| None::<ProfileVerification>);
    let mut pending = use_signal(|| false);
    let mut error = use_signal(|| None::<&'static str>);
    let mut source = use_signal(|| "native_storage".to_owned());
    rsx! {
        details {
            summary {"Открыть существующий профиль"}
            label {"Источник"
                select {class:"select",value:"{source}",disabled:*pending.read(),
                    onchange:move |event| {source.set(event.value());report.set(None);verified.set(None);error.set(None);},
                    option {value:"native_storage","Native Storage / Evaluation Preview"}
                    option {value:"node","Electron · Compute v2"}
                    option {value:"local_standalone","Отдельный локальный профиль"}
                }
            }
            button {class:"secondary",disabled:*pending.read(),
                onclick: move |_| {
                    let Some(api) = state.local() else { return };
                    pending.set(true);
                    let selected = source.peek().clone();
                    spawn(async move {
                        if let Some(folder) = rfd::AsyncFileDialog::new().pick_folder().await {
                            error.set(None);
                            report.set(None);
                            verified.set(None);
                            match api.post("/api/workspace/profile-plan", &json!({"path":folder.path(),"source":selected})).await {
                                Ok(value) => report.set(Some(value)),
                                Err(problem) => error.set(Some(if problem.is("PROFILE_LAYOUT_AMBIGUOUS") {
                                    "Найдено несколько профилей. Выберите папку нужного профиля."
                                } else {
                                    "Не удалось прочитать профиль Kvalah. Проверьте папку и доступ к ней."
                                })),
                            }
                        }
                        pending.set(false);
                    });
                },
                if *pending.read() {"Проверяем профиль…"} else {"Выбрать папку профиля"}
            }
            if let Some(message) = *error.read() {
                p {role:"alert","{message}"}
            }
            if let Some(plan) = report.read().as_ref() {
                div {role:"status",
                    p {
                        match plan.kind.as_str() {
                            "native_storage" => "Зарегистрированный профиль Rust Worker",
                            "local_standalone" => "Локальный профиль чата и Agent",
                            _ => "Профиль действующей оболочки Electron",
                        }
                    }
                    p { match plan.credential.as_str() {
                        "os_sealed" => "Сохранён защищённый ключ Worker.",
                        "unsealed" => "Ключ Worker сохранён без системной защиты.",
                        "local_only" => "Этот профиль использует локальную историю и настройки провайдера.",
                        _ => "Ключ Worker отсутствует.",
                    } }
                    p { match plan.registration.as_str() {
                        "stored_identity_matches" => "Сохранённая регистрация соответствует ключу и pin координатора.",
                        "stored_identity_mismatch" => "Данные регистрации, ключа или pin различаются.",
                        "enrollment_missing" => "Запись регистрации отсутствует.",
                        "local_only" => "Регистрация Worker для этого профиля не требуется.",
                        _ => "Регистрация ждёт проверки через действующую оболочку.",
                    } }
                    if plan.writer == "busy_or_inaccessible" {
                        p {"Профиль занят или недоступен для проверки."}
                    }
                    if plan.storage_consent == Some(true) { p {"Согласие на Storage сохранено."} }
                    if plan.evaluation_consent == Some(true) { p {"Согласие на Evaluation сохранено."} }
                    if plan.paused == Some(true) { p {"Участие приостановлено."} }
                    if plan.handoff.preparation_pending && !plan.handoff.record_present {
                        p {"Подготовка прервалась. Продолжите или отмените её в прежней оболочке Native Storage."}
                    }
                    if plan.handoff.record_present && !plan.handoff.binding_verified {
                        p {role:"alert","Квитанция переноса повреждена или относится к другой регистрации."}
                    }
                    if let Some(result)=verified.read().as_ref() {
                        if result.credential_open_verified {
                            p {"Доступ к системному ключу и владение им подтверждены."}
                        }
                        if let Some(code)=result.error.as_deref() {
                            p {role:"alert",
                                match code {
                                    "PROFILE_SYSTEM_KEY_UNAVAILABLE" => "Системное хранилище не открыло ключ профиля.",
                                    "PROFILE_WORKSPACE_UNAVAILABLE" => "Рабочая папка профиля недоступна.",
                                    _ => "Хранилище не подтвердило владение ключом регистрации.",
                                }
                            }
                        }
                    }
                    if verified.read().as_ref().is_some_and(|result| result.service_open_ready)
                        && let Some(path) = plan.verify_path.clone()
                    {
                        button {class:"secondary",
                            onclick:move |_|{
                                let opened=std::env::current_exe().and_then(|exe| std::process::Command::new(exe)
                                    .arg("--profile-base").arg(&crate::options().base)
                                    .arg("--registered-profile").arg(&path).spawn());
                                if opened.is_err() {error.set(Some("Не удалось запустить Rust Workspace с выбранным профилем."));}
                            },"Подключить профиль в новом окне"}
                    } else if let (Some(path), Some(verification)) =
                        (plan.verify_path.clone(), plan.handoff.verification.clone())
                    {
                        button {class:"secondary", disabled:*pending.read(),
                            onclick:move |_|{
                                let Some(api)=state.local() else { return };
                                let path=path.clone();
                                let verification=verification.clone();
                                error.set(None);
                                pending.set(true);
                                spawn(async move {
                                    match api.post("/api/workspace/profile-verify",
                                        &json!({"path":path,"verification":verification})).await
                                    {
                                        Ok(value)=>verified.set(Some(value)),
                                        Err(problem)=>{
                                            verified.set(None);
                                            error.set(Some(if problem.is("PROFILE_WRITER_BUSY") || problem.is("PROFILE_WORKER_BUSY") {
                                                "Профиль занят. Закройте прежний Worker и повторите проверку."
                                            } else if problem.is("PROFILE_APPROVAL_STALE") {
                                                "Профиль изменился. Выберите папку повторно."
                                            } else {
                                                "Проверка ключа прервалась. Проверьте доступ к системному хранилищу."
                                            }));
                                        }
                                    }
                                    pending.set(false);
                                });
                            },"Проверить системный ключ"}
                    } else if plan.kind=="native_storage" && !plan.handoff.record_present {
                        p {"Подтвердите перенос ключа в прежней оболочке Native Storage. После её закрытия снова проверьте профиль."}
                    }
                    if let Some(cutover)=&plan.node_cutover {
                        NodeCutover { plan: cutover.clone(), on_imported: {
                            let reviewed=cutover["plan"].clone();
                            move |fresh| {
                                let still_selected=report.peek().as_ref()
                                    .and_then(|current|current.node_cutover.as_ref())
                                    .is_some_and(|active|active["plan"]==reviewed);
                                if still_selected { report.set(Some(fresh)); }
                            }
                        } }
                    }
                }
            }
        }
    }
}

#[component]
fn NodeCutover(plan: Value, on_imported: EventHandler<ProfileAssessment>) -> Element {
    let mut migrating = use_signal(|| false);
    let mut migration_error = use_signal(|| None::<&'static str>);
    let state = use_context::<State>();
    let code = plan["blocker"].as_str();
    let ready = plan["plan"].as_str().filter(|value| valid_digest(value));
    let policy=&plan["policy"];
    let recorded=&plan["recorded_usage"];
    let args = json!([
        format!("--user-data-dir={}",plan["source_path"].as_str().unwrap_or_default()),
        "--import-node-compute-workspace",
        format!("--node-compute-plan={}",ready.unwrap_or_default())
    ]).to_string();
    rsx! {
        article {class:"card node-cutover",
            h3 {"Перенос регистрации Compute v2"}
            if let Some(code)=code {
                p {role:"alert",
                    match code {
                        "SOURCE_REQUIRES_QUIESCENCE" => "Закройте старый Worker и повторите проверку.",
                        "NODE_PROFILE_OUTBOX_PENDING" | "NODE_PROFILE_OUTBOX_UNKNOWN" =>
                            "Есть доставка с неизвестным итогом. Завершите её в прежней оболочке и заново проверьте профиль.",
                        "NODE_PROFILE_KEY_MUST_BE_OS_SEALED" =>
                            "В этом профиле нет ключа, защищённого системным хранилищем.",
                        "NODE_DESKTOP_PROFILE_REQUIRED" | "NODE_PROFILE_INCOMPLETE" =>
                            "Выберите папку старой оболочки, в которой находится data/compute-v2.",
                        "NODE_PROFILE_NOT_READY_FOR_HANDOFF" =>
                            "Завершите текущую настройку в старой оболочке и повторите проверку.",
                        "NATIVE_WORKSPACE_DESTINATION_EXISTS" | "NODE_PROFILE_IMPORT_ALREADY_FENCED" =>
                            "Есть другой профиль или незавершённый перенос. Сначала разрешите конфликт в совместимой оболочке.",
                        _ => "Состояние старого профиля не удалось подтвердить.",
                    }
                }
                details {summary {"Код диагностики"} code {"{code}"}}
            } else if let Some(approval)=ready {
                if plan["phase"] == "published" {
                    p {"Регистрация перенесена. Проверьте системный ключ ещё раз перед открытием профиля."}
                    if let Some(path)=plan["target_path"].as_str().map(str::to_owned) {
                        button {class:"primary",disabled:*migrating.read(),
                            onclick:move |_|{
                                let Some(api)=state.local() else { return };
                                let epoch=state.session.peek().epoch.clone();
                                let path=path.clone();
                                migrating.set(true);
                                migration_error.set(None);
                                spawn(async move {
                                    let result=api.post("/api/workspace/profile-plan",
                                        &json!({"path":path,"source":"native_storage"})).await;
                                    if state.session.peek().epoch == epoch {
                                        match result {
                                            Ok(fresh)=>on_imported.call(fresh),
                                            Err(_)=>migration_error.set(Some("Не удалось проверить опубликованный профиль.")),
                                        }
                                    }
                                    migrating.set(false);
                                });
                            },"Проверить перенесённый профиль"}
                    }
                } else {
                    p {"Переносятся регистрация, защищённый ключ, ограничения и учтённый расход. Старые данные и история согласий сохраняются в исходной папке."}
                    p {"Для передачи данных потребуется отдельное согласие. Мост проверит у координатора, завершены ли задания, прежде чем открыть профиль в Rust."}
                    if cfg!(windows) && let Some(path)=plan["source_path"].as_str().map(str::to_owned) {
                        button {class:"primary",disabled:*migrating.read(),
                            onclick:{
                                let approval=approval.to_owned();
                                move |_|{
                                    let Some(api)=state.local() else { return };
                                    let epoch=state.session.peek().epoch.clone();
                                    let path=path.clone();
                                    let approval=approval.clone();
                                    migrating.set(true);
                                    migration_error.set(None);
                                    spawn(async move {
                                        let outcome=run_node_bridge(&path,&approval).await;
                                        if state.session.peek().epoch == epoch {
                                            match outcome {
                                                Ok(true)=>match api.post("/api/workspace/profile-plan",
                                                    &json!({"path":path,"source":"node"})).await {
                                                    Ok(fresh) if state.session.peek().epoch==epoch=>on_imported.call(fresh),
                                                    _=>migration_error.set(Some("Проверьте исходную папку, чтобы обновить состояние переноса.")),
                                                },
                                                Ok(false)=>(),
                                                Err(problem)=>migration_error.set(Some(problem)),
                                            }
                                        }
                                        migrating.set(false);
                                    });
                                }
                            },"Перенести регистрацию"}
                    } else {
                        p {"Доступ к ключу macOS требует совместимой подписанной оболочки."}
                    }
                }
                if let Some(problem)=*migration_error.read() { p {role:"alert","{problem}"} }
                dl {class:"diagnostics-list",
                    dt {"Устройство"} dd {"{plan[\"device\"].as_str().unwrap_or_default()}"}
                    dt {"Координатор"} dd {"{plan[\"endpoint\"].as_str().unwrap_or_default()}"}
                    if let Some(limit)=policy["daily_traffic_mb"].as_f64() {
                        dt {"Дневной лимит трафика"} dd {"{limit} МиБ"}
                    }
                    if let (Some(day),Some(bytes))=(recorded["day"].as_str(),recorded["usage"]["bytes"].as_u64()) {
                        dt {"Учтено за {day}"} dd {"{human_bytes(bytes)}"}
                    }
                    dt {"Пауза"} dd { if plan["paused"]==true {"Приостановлено"}else{"Не установлена"} }
                }
                details {summary {"Отпечаток и параметры переноса"}
                    dl {class:"diagnostics-list",
                        dt {"TLS-отпечаток"} dd {"{plan[\"pin\"].as_str().unwrap_or_default()}"}
                        dt {"План"} dd {"{approval}"}
                        dt {"Исходный профиль"} dd {"{plan[\"source_path\"].as_str().unwrap_or_default()}"}
                        dt {"Записи согласия"} dd {"{plan[\"consent_records\"].as_u64().unwrap_or_default()} · отозвано {plan[\"revoked_records\"].as_u64().unwrap_or_default()}"}
                    }
                    if plan["phase"]!="published" {
                        p {"Запустите одноразовый мост в совместимой оболочке с этими аргументами. Он повторно сверит план перед открытием ключа."}
                        button {class:"secondary",onclick:move |_|copy_diagnostics(state,&args),"Копировать аргументы моста"}
                    }
                }
            }
        }
    }
}

async fn run_node_bridge(path: &str, plan: &str) -> Result<bool, &'static str> {
    let executable = std::env::current_exe().map_err(|_| "Папка приложения недоступна.")?;
    let root = executable.parent().ok_or("Папка приложения недоступна.")?;
    let bridge = root.join("node-bridge");
    let runtime = bridge.join("electron.exe");
    let app = bridge.join("app");
    if !runtime.is_file() || !app.join("package.json").is_file() {
        return Err("Распакуйте комплект моста Windows в папку приложения и повторите перенос.");
    }
    let status = tokio::process::Command::new(runtime)
        .arg(app)
        .arg(path)
        .arg(plan)
        .current_dir(root)
        .env_remove("ELECTRON_RUN_AS_NODE")
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .map_err(|_| "Одноразовый мост не запустился.")?;
    match status.code() {
        Some(0) => Ok(true),
        Some(3) => Ok(false),
        _ => Err("Перенос остановлен. Повторно проверьте исходный профиль и регистрацию."),
    }
}

#[component]
fn InterfaceLanguage() -> Element {
    let mut state = use_context::<State>();
    let mut changing = use_signal(|| false);
    let setting = state.settings.read();
    let current = if setting["languageSource"] == "user" {
        setting["language"].as_str().unwrap_or("ru")
    } else {
        "auto"
    };
    rsx! {
        label {"Язык интерфейса"
            select {class:"select",value:current,disabled:*changing.read(),onchange:move |event| {
                let Some(api)=state.local() else { return };
                let selected=event.value();
                let fallback=state.settings.peek()["language"].as_str().unwrap_or("ru").to_owned();
                changing.set(true);
                spawn(async move {
                    let (language,source)=if selected=="auto" {
                        let candidates=dioxus_document::eval("return navigator.languages;")
                            .join::<Vec<String>>().await.unwrap_or_default();
                        let found=candidates.iter().find_map(|value| {
                            let normal=value.to_ascii_lowercase();
                            let base=normal.split('-').next()?;
                            if base=="pt" {return Some("pt-BR".to_owned());}
                            if base=="zh" {return Some("zh-CN".to_owned());}
                            ["ru","en","uk","de","fr","es","tr","ja"].contains(&base).then(||base.to_owned())
                        });
                        (found.unwrap_or(fallback),"auto")
                    } else {(selected,"user")};
                    match api.post("/api/language",&json!({"language":language,"source":source})).await {
                        Ok(settings)=>state.settings.set(settings),
                        Err(error)=>state.error(error),
                    }
                    changing.set(false);
                });
            },
                option {value:"auto","Системный"}
                for (id,name) in [("ru","Русский"),("en","English"),("uk","Українська"),("de","Deutsch"),("fr","Français"),
                    ("es","Español"),("pt-BR","Português"),("zh-CN","简体中文"),("tr","Türkçe"),("ja","日本語")] {
                    option {value:id,"{name}"}
                }
            }
        }
    }
}

#[component]
fn SettingText(label: &'static str, field: &'static str) -> Element {
    let state = use_context::<State>();
    let value = state.settings.read()[field]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    rsx! {label { "{label}"
        input {class:"field",value,oninput:move|event|update(state.settings,field,json!(event.value()))}
    }}
}

#[component]
fn SettingNumber(label: &'static str, field: &'static str) -> Element {
    let state = use_context::<State>();
    let value = state.settings.read()[field].as_u64().unwrap_or_default();
    rsx! {label {"{label}"
        input {class:"field",r#type:"number",min:"1",value:"{value}",
            onchange:move|event|if let Ok(number)=event.value().parse::<u64>(){update(state.settings,field,json!(number));}}
    }}
}

#[derive(Clone, Copy, PartialEq)]
enum Edit {
    Rename,
    Archive,
    Rewind,
    Undo,
}

#[derive(Clone, PartialEq)]
struct EditTarget {
    epoch: String,
    chat: String,
    revision: Option<String>,
    name: String,
}

#[derive(Clone, PartialEq)]
struct Intent {
    target: EditTarget,
    action: Edit,
    key: String,
}

impl Intent {
    fn body(&self, title: &str) -> (&'static str, Value) {
        let target = &self.target;
        match self.action {
            Edit::Rename => (
                "/api/rename",
                json!({"id":target.chat,"title":title,"expectedRevision":target.revision}),
            ),
            Edit::Archive => (
                "/api/chats/delete",
                json!({"id":target.chat,"expectedRevision":target.revision}),
            ),
            Edit::Rewind => (
                "/api/project/rewind",
                json!({"chatId":target.chat,"checkpointId":self.key,"expectedRevision":target.revision}),
            ),
            Edit::Undo => (
                "/api/project/undo",
                json!({"chatId":target.chat,"changeId":self.key,"expectedRevision":target.revision}),
            ),
        }
    }
}

#[component]
pub fn ContextDrawer() -> Element {
    let state = use_context::<State>();
    let selected = state.selected.read().body.clone();
    let mut title = use_signal(String::new);
    let mut edit = use_signal(|| None::<Intent>);
    let id = selected
        .as_ref()
        .map(|record| record.id.clone())
        .unwrap_or_default();
    let revision = selected
        .as_ref()
        .and_then(|record| record.persistence.as_ref())
        .map(|state| state.revision.clone());
    let target = EditTarget {
        epoch: state.session.read().epoch.clone(),
        chat: id.clone(),
        revision: revision.clone(),
        name: selected
            .as_ref()
            .and_then(|record| record.title.clone())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| id.clone()),
    };
    let detail = use_resource(move || {
        let current = state.selected.read().body.as_ref().map(|record| {
            (
                record.id.clone(),
                record
                    .persistence
                    .as_ref()
                    .map(|item| item.revision.clone()),
            )
        });
        async move {
            let (id, revision) = current?;
            let api = state.local()?;
            api.get::<Value>("/api/project", &[("chatId", &id)])
                .await
                .ok()
                .map(|value| (id, revision, value))
        }
    });
    let seen = detail.read();
    let seen = seen
        .as_ref()
        .and_then(Option::as_ref)
        .and_then(|(owner, version, data)| (owner == &id && version == &revision).then_some(data));
    let rules = seen.and_then(|value| value["allowRules"].as_array());
    let points = seen.and_then(|value| value["checkpoints"].as_array());
    let changes = seen.and_then(|value| value["workflow"]["changes"].as_array());
    let active = state.live.read().is_some();
    rsx! {
        aside {class:"drawer",aria_label:"Контекст диалога",
            h2 {"Контекст диалога"}
            if let Some(record)=selected.as_ref() {
                div {class:"row-actions",
                    button {class:"secondary", disabled:active,onclick:{
                        let current=record.title.as_deref().filter(|name|name.chars().count()<=80)
                            .unwrap_or_default().to_owned();
                        let target=target.clone();
                        move |_|{title.set(current.clone());edit.set(Some(Intent{target:target.clone(),action:Edit::Rename,key:String::new()}));}
                    },"Переименовать"}
                    button {class:"secondary",disabled:active,onclick:{
                        let target=target.clone();
                        move |_|edit.set(Some(Intent{target:target.clone(),action:Edit::Archive,key:String::new()}))
                    },"В архив"}
                    button {class:"secondary",onclick:{let id=id.clone();move |_|export(state,id.clone())},"Экспорт"}
                }
                h3 {"Проект"}
                if let Some(project)=record.project.as_ref() { p { "{project.path}" } }
                else { p {"К диалогу пока не прикреплена папка."} }
                button {class:"secondary", disabled:active,onclick:{
                    let id=id.clone();
                    let revision=revision.clone();
                    let epoch=target.epoch.clone();
                    move |_| {
                        let id=id.clone();
                        let revision=revision.clone();
                        let epoch=epoch.clone();
                        spawn(async move {
                            if let Some(folder)=rfd::AsyncFileDialog::new().pick_folder().await {
                                change(state, "/api/project/open", json!({"chatId":id,"path":folder.path(),
                                    "expectedRevision":revision,"epoch":epoch,"selectedFolder":true}), id, false);
                            }
                        });
                    }
                },"Выбрать папку"}
                if let Some(changes)=changes.filter(|rows|!rows.is_empty()) {
                    h3 {"Изменения"}
                    for row in changes.iter().rev().take(12) {
                        div {class:"row-actions",
                            span { {row["path"].as_str().unwrap_or_default()} }
                            button {class:"quiet",disabled:active || row["undone"]==true,onclick:{
                                let key=row["id"].as_str().unwrap_or_default().to_owned();
                                let target=target.clone();
                                move |_|edit.set(Some(Intent{target:target.clone(),action:Edit::Undo,key:key.clone()}))
                            },"Отменить"}
                        }
                    }
                }
                if let Some(points)=points.filter(|rows|!rows.is_empty()) {
                    h3 {"Контрольные точки"}
                    for row in points.iter().take(12) {
                        div {class:"row-actions",
                            span { {row["label"].as_str().unwrap_or_default()} }
                            button {class:"quiet",disabled:active,onclick:{
                                let key=row["id"].as_str().unwrap_or_default().to_owned();
                                let target=target.clone();
                                move |_|edit.set(Some(Intent{target:target.clone(),action:Edit::Rewind,key:key.clone()}))
                            },"Восстановить"}
                        }
                    }
                }
                if let Some(rules)=rules.filter(|rows|!rows.is_empty()) {
                    h3 {"Правила доступа"}
                    for rule in rules.iter().take(12) { pre { "{rule}" } }
                }
            } else { p {"Откройте диалог, чтобы посмотреть его данные."} }
        }
        if let Some(intent)=edit.read().clone() {
            dialog {id:"workspace-confirm",class:"dialog",aria_label:"Изменение диалога",
                onmounted:move |_| {
                    dioxus_document::eval("document.getElementById('workspace-confirm')?.showModal()");
                },
                onkeydown:move |event| {
                    event.stop_propagation();
                    if event.key()==Key::Escape {
                        event.prevent_default();
                        dioxus_document::eval("document.getElementById('workspace-confirm')?.close()");
                        edit.set(None);
                    }
                },
                    h2 {match intent.action {Edit::Rename=>"Новое название",Edit::Archive=>"Перенести диалог в архив?",
                        Edit::Rewind=>"Восстановить файлы из контрольной точки?", Edit::Undo=>"Отменить изменение файла?"}}
                    p { "{intent.target.name}" }
                    if intent.action==Edit::Rename {
                        input {class:"field",aria_label:"Название",autofocus:true,value:"{title}",
                            oninput:move|event|title.set(event.value())}
                    }
                    div {class:"row-actions",
                        button {class:"primary",disabled:intent.action==Edit::Rename && title.read().trim().is_empty(),onclick:move |_|{
                            dioxus_document::eval("document.getElementById('workspace-confirm')?.close()");
                            edit.set(None);
                            if state.session.peek().epoch == intent.target.epoch {
                                let (route, body) = intent.body(&title.peek());
                                change(state,route,body,intent.target.chat.clone(),intent.action==Edit::Archive);
                            } else {
                                state.inform("Сервис перезапустился. Откройте диалог повторно.");
                            }
                        },"Подтвердить"}
                        button {class:"secondary",onclick:move |_|{
                            dioxus_document::eval("document.getElementById('workspace-confirm')?.close()");
                            edit.set(None);
                        },"Отмена"}
                    }
            }
        }
    }
}

fn change(mut state: State, route: &'static str, body: Value, id: String, archive: bool) {
    if let Some(api) = state.local() {
        spawn(async move {
            match api.post::<Value>(route, &body).await {
                Ok(_) => {
                    state.reset_page();
                    if state.selected.peek().id == id {
                        if archive {
                            state.selected.set(Default::default());
                        } else {
                            state.load(id, false);
                        }
                    }
                }
                Err(error) => state.error(error),
            }
            state.reconcile_pending();
        });
    }
}

fn export(state: State, id: String) {
    if let Some(api) = state.local() {
        let reservation = match api.reserve_bulk(crate::api::RECORD_BYTES) {
            Ok(reservation) => reservation,
            Err(error) => {
                state.error(error);
                return;
            }
        };
        spawn(async move {
            let _reservation = reservation;
            let Some(file) = rfd::AsyncFileDialog::new()
                .set_file_name("kvalah-chat.json")
                .save_file()
                .await
            else {
                return;
            };
            match api.export(&id).await {
                Ok(bytes) => {
                    if std::fs::write(file.path(), bytes).is_err() {
                        state.inform("Экспорт не удалось записать.");
                    } else {
                        state.inform("Диалог экспортирован.");
                    }
                }
                Err(error) => state.error(error),
            }
        });
    }
}

#[cfg(test)]
mod device_panel_tests {
    use super::{human_bytes, verified_transfer};
    use serde_json::json;

    #[test]
    fn completion_requires_bound_authenticated_full_transfer() {
        let receipt = json!({
            "phase":"committed","confirmation":"authenticated_coordinator","generation":1,
            "assignment":"job-1","total_bytes":8388608,"durable_bytes":8388608,
            "artifact_sha256":"a".repeat(64)
        });
        assert_eq!(verified_transfer(&receipt), Some(8388608));
        for (field, invalid) in [
            ("confirmation", json!(null)), ("phase", json!("accepted")),
            ("generation", json!(0)), ("artifact_sha256", json!("not a hash")),
            ("assignment", json!("")), ("durable_bytes", json!(8388607)),
        ] {
            let mut changed = receipt.clone();
            changed[field] = invalid;
            assert_eq!(verified_transfer(&changed), None, "{field}");
        }
        assert_eq!(human_bytes(8388608), "8 МиБ");
        assert_eq!(human_bytes(1572864), "1.50 МиБ");
    }
}
