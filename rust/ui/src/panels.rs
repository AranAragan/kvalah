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
    let state = use_context::<State>();
    let mut observed = use_signal(|| None::<Result<Value, String>>);
    use_future(move || async move {
        if let Some(api) = state.local() {
            observed.set(Some(
                api.get("/api/devices", &[])
                    .await
                    .map_err(|error| error.detail),
            ));
        }
    });
    let source = observed.read();
    let connected = source.as_ref().and_then(|result| result.as_ref().ok());
    let devices = connected.and_then(|rows| {
        rows["peers"]
            .as_array()
            .or_else(|| rows["devices"].as_array())
    });
    rsx! {
        div {class:"cards",
            article {class:"card",
                h3 { "Это устройство" }
                p { "{std::env::consts::OS} {std::env::consts::ARCH}" }
                p { if source.as_ref().is_some_and(Result::is_ok) { "Локальный сервис на связи" } else { "Ожидаю данные сервиса" } }
            }
            article {class:"card",
                h3 { "Удалённые устройства" }
                p { if state.session.read().capabilities.remote_execution {
                    "Удалённое выполнение доступно."
                } else if state.session.read().capabilities.enrollment {
                    "Подключение Worker к координатору отображается в карточке регистрации."
                } else {
                    "Зарегистрированный профиль можно подключить в настройках."
                }}
                if let Some(Err(error))=source.as_ref() { p {role:"alert","{error}"} }
            }
            if state.session.read().capabilities.enrollment {
                RegisteredWorker { show_controls: true }
            }
            if let Some(devices)=devices {
                for device in devices.iter().take(64) {
                    article { class:"card", h3 {"{device_name(device)}"} p {"{device_status(device)}"} }
                }
            }
        }
    }
}

#[component]
fn RegisteredWorker(show_controls: bool) -> Element {
    let state = use_context::<State>();
    let mut status = use_signal(|| None::<Value>);
    let mut stale = use_signal(|| false);
    let mut action_pending = use_signal(|| false);
    let mut action_error = use_signal(|| false);
    let mut command_generation = use_signal(|| 0u64);
    let caps = state.session.read().capabilities.clone();
    use_future(move || async move {
        loop {
            if let Some(api) = state.local()
                && !*action_pending.peek()
            {
                let generation = *command_generation.peek();
                let result = api.get::<Value>("/api/compute/v2/state", &[]).await;
                if generation == *command_generation.peek() {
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
        if *action_pending.peek() { return; }
        let live_link = status.peek().as_ref().and_then(expected_link);
        if expected.is_some() && live_link != expected {
            action_error.set(true);
            return;
        }
        if let Some(link) = live_link {
            data["expected_link"] = link;
        }
        action_pending.set(true);
        let generation = command_generation.peek().saturating_add(1);
        command_generation.set(generation);
        spawn(async move {
            let change = api.post::<Value>(&format!("/api/compute/v2/{route}"), &data).await;
            let polled = api.get::<Value>("/api/compute/v2/state",&[]).await;
            if generation == *command_generation.peek() {
                action_error.set(change.is_err());
                match polled {
                    Ok(value) => { status.set(Some(value)); stale.set(false); }
                    Err(_) => stale.set(true),
                }
                action_pending.set(false);
            }
        });
    };
    let snapshot = status.read();
    rsx! {
        article {class:"card",
            h3 {"Регистрация Worker"}
            if *stale.read() { p {role:"status","Связь с локальным сервисом прервана. Показаны последние полученные данные."} }
            if let Some(value) = snapshot.as_ref() {
                if value["feature_enabled"] != true {
                    p {"Участие в Compute выключено."}
                    if show_controls {
                        button {class:"secondary",disabled:*action_pending.read() || *stale.read(),
                            onclick:move |_|update("feature",json!({"enabled":true}),None),
                            "Включить Compute"}
                    }
                } else {
                    if let Some(device)=value["link"]["device_id"].as_str() { p {"{device}"} }
                    if let Some(endpoint)=value["link"]["endpoint"].as_str() { p {"{endpoint}"} }
                    p {
                        if value["manual_pause"]==true {
                            "Участие приостановлено"
                        } else if value["consent"]["current"].is_null() {
                            if consent_revoked(value) {"Согласие отозвано."} else {"Требуется согласие на участие."}
                        } else if value["worker"]["connection_ready"]==true {
                            "Координатор на связи"
                        } else if value["worker"]["last_heartbeat_at_ms"].is_null()
                            && value["worker"]["last_error"].is_null()
                            && !value["worker"].is_null()
                        {
                            "Ожидаем первое подтверждение связи"
                        } else {
                            "Координатор недоступен. Worker восстанавливает связь."
                        }
                    }
                    if let Some(heartbeat)=value["worker"]["last_heartbeat_at_ms"].as_u64() {
                        p {"Последний подтверждённый heartbeat · {age_seconds(heartbeat)} с назад"}
                    }
                    for (role, label, supported) in [
                        ("storage", "Передача данных", caps.storage_transfer),
                        ("evaluation", "Оценка", caps.evaluation),
                        ("delivery", "Доставка результатов", caps.delivery),
                    ] {
                        p { key:"{role}", "{label} · {role_status(&value[\"roles\"][role], supported)}" }
                    }
                    if let Some(bytes)=value["worker"]["admission_sensors"]["ram_available_bytes"].as_u64()
                        && let Some(age)=value["worker"]["admission_sensors"]["ram_age_ms"].as_u64()
                    {
                        p {"Оценка Worker · свободно {gib(bytes)} ГиБ · замер {age / 1000} с назад"}
                    }
                    if let Some(progress)=value["worker"]["transfer_progress"].as_object()
                        && let (Some(durable),Some(total))=(progress.get("durable_bytes").and_then(Value::as_u64),
                                                           progress.get("total_bytes").and_then(Value::as_u64))
                    {
                        p {role:"status","Передача · подтверждено {durable} из {total} Б"}
                        if progress.get("phase").and_then(Value::as_str)==Some("committed")
                            && let Some(digest)=progress.get("artifact_sha256").and_then(Value::as_str)
                        {
                            p {role:"status","Координатор подтвердил завершение · SHA-256 {digest}"}
                            if let Some(assignment)=progress.get("assignment").and_then(Value::as_str)
                                && let Some(generation)=progress.get("generation").and_then(Value::as_u64)
                            {
                                p {"Задание {assignment} · поколение {generation}"}
                            }
                        }
                    }
                    if show_controls && caps.storage_transfer
                        && value["roles"]["storage"]["consented"]!=true
                        && value["consent"]["current"]["scopes"]["compute"]!=true
                        && let (Some(authority),Some(terms))=(expected_link(value),
                            value["consent"]["text"]["text_revision"].as_str())
                    {
                        button {class:"secondary",disabled:*action_pending.read() || *stale.read(),
                            onclick:{
                                let details=storage_consent_details(&authority);
                                let consent=json!({"project_id":authority["project_id"],"text_revision":terms,
                                    "compute":false,"prepare":false,"storage_delivery":true,
                                    "evaluation":value["roles"]["evaluation"]["consented"]==true,
                                    "expected_consent":value["consent"]["current"]});
                                move |_|{
                                    let details=details.clone();
                                    let consent=consent.clone();
                                    let authority=authority.clone();
                                    spawn(async move {
                                        if rfd::AsyncMessageDialog::new().set_title("Разрешение на передачу данных")
                                            .set_description(details).set_buttons(rfd::MessageButtons::YesNo).show().await
                                            == rfd::MessageDialogResult::Yes
                                        {
                                            update("consent/accept",consent,Some(authority));
                                        }
                                    });
                                }
                            },"Разрешить задания передачи"}
                    }
                    if show_controls && !value["consent"]["current"].is_null() {
                        div {class:"row-actions",
                            if value["participation"]!=true {
                                button {class:"secondary",disabled:*action_pending.read() || *stale.read(),
                                    onclick:move |_|update("participation",json!({"enabled":true}),None),
                                    "Включить участие"}
                            }
                            button {class:"secondary",disabled:*action_pending.read() || *stale.read(),
                                onclick:move |_| update("link/refresh",json!({}),None),"Обновить связь"}
                            button {class:"secondary",disabled:*action_pending.read() || *stale.read(),
                                onclick:{
                                    let operation=if value["manual_pause"]==true {"resume"} else {"pause"};
                                    move |_| update(operation,json!({}),None)
                                },
                                if value["manual_pause"]==true {"Возобновить участие"} else {"Приостановить участие"}
                            }
                            button {class:"secondary",disabled:*action_pending.read() || *stale.read(),
                                onclick:{
                                    let expected=expected_link(value);
                                    let consent=value["consent"]["current"].clone();
                                    move |_|{
                                        let expected=expected.clone();
                                        let consent=consent.clone();
                                        spawn(async move {
                                            if rfd::AsyncMessageDialog::new().set_title("Kvalah")
                                                .set_description("Отозвать согласие на участие этого устройства?")
                                                .set_buttons(rfd::MessageButtons::YesNo).show().await
                                                == rfd::MessageDialogResult::Yes
                                            {
                                                update("consent/revoke",json!({"expected_consent":consent}),expected);
                                            }
                                        });
                                    }
                                },"Отозвать согласие"}
                        }
                    }
                    if *action_error.read() { p {role:"alert","Действие не подтверждено. Проверьте текущее состояние Worker."} }
                }
            } else {
                p {"Ожидаем состояние регистрации."}
            }
        }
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
    format!("Разрешить этому координатору назначать подписанные задания передачи? Governor продолжит применять действующие ограничения ресурсов и сети.\n\nПроект {}\n{}\nОтпечаток {}",
        link["project_id"].as_str().unwrap_or_default(),
        link["endpoint"].as_str().unwrap_or_default(),
        link["fingerprint"].as_str().unwrap_or_default())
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
                    } else if plan.kind=="node" {
                        p {"Профиль Compute v2 пока открывается в действующей оболочке Electron."}
                    }
                }
            }
        }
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
