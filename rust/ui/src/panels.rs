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
    let caps = state.session.read().capabilities.clone();
    use_future(move || async move {
        loop {
            if let Some(api) = state.local() {
                match api.get::<Value>("/api/compute/v2/state", &[]).await {
                    Ok(value) => { status.set(Some(value)); stale.set(false); }
                    Err(_) => stale.set(true),
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });
    let mut update = move |route: &'static str| {
        let Some(api) = state.local() else { return };
        action_pending.set(true);
        spawn(async move {
            let change = api.post::<Value>(&format!("/api/compute/v2/{route}"), &json!({})).await;
            action_error.set(change.is_err());
            if let Ok(value)=api.get::<Value>("/api/compute/v2/state",&[]).await {
                status.set(Some(value));
                stale.set(false);
            }
            action_pending.set(false);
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
                } else {
                    if let Some(device)=value["link"]["device_id"].as_str() { p {"{device}"} }
                    if let Some(endpoint)=value["link"]["endpoint"].as_str() { p {"{endpoint}"} }
                    p {
                        if value["worker"]["connection_ready"]==true {
                            "Координатор на связи"
                        } else if value["manual_pause"]==true {
                            "Участие приостановлено"
                        } else if value["consent"]["current"].is_null() {
                            "Требуется согласие на участие"
                        } else {
                            "Свежая связь с координатором не подтверждена"
                        }
                    }
                    if let Some(heartbeat)=value["worker"]["last_heartbeat_at_ms"].as_u64() {
                        p {"Последний heartbeat — {heartbeat} мс Unix"}
                    }
                    if !show_controls {
                        for (role, label, supported) in [
                            ("storage", "Передача данных", caps.storage_transfer),
                            ("evaluation", "Evaluation", caps.evaluation),
                            ("delivery", "Доставка результатов", caps.delivery),
                        ] {
                            p { key:"{role}", "{label} · {role_status(&value[\"roles\"][role], supported)}" }
                        }
                    }
                    if show_controls && !value["consent"]["current"].is_null() {
                        div {class:"row-actions",
                            button {class:"secondary",disabled:*action_pending.read() || *stale.read(),
                                onclick:move |_| update("link/refresh"),"Обновить связь"}
                            button {class:"secondary",disabled:*action_pending.read() || *stale.read(),
                                onclick:{
                                    let operation=if value["manual_pause"]==true {"resume"} else {"pause"};
                                    move |_| update(operation)
                                },
                                if value["manual_pause"]==true {"Возобновить участие"} else {"Приостановить участие"}
                            }
                            button {class:"secondary",disabled:*action_pending.read() || *stale.read(),
                                onclick:move |_|{
                                    spawn(async move {
                                        if rfd::AsyncMessageDialog::new().set_title("Kvalah")
                                            .set_description("Отозвать согласие на участие этого устройства?")
                                            .set_buttons(rfd::MessageButtons::YesNo).show().await
                                            == rfd::MessageDialogResult::Yes
                                        {
                                            update("consent/revoke");
                                        }
                                    });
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
        "допуск пока не подтверждён"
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
    prepared_path: Option<std::path::PathBuf>,
    registration: String,
    storage_consent: Option<bool>,
    evaluation_consent: Option<bool>,
    paused: Option<bool>,
}

#[component]
fn ProfilePlan() -> Element {
    let state = use_context::<State>();
    let mut report = use_signal(|| None::<ProfileAssessment>);
    let mut pending = use_signal(|| false);
    let mut error = use_signal(|| None::<&'static str>);
    let mut source = use_signal(|| "native_storage".to_owned());
    rsx! {
        details {
            summary {"Открыть существующий профиль"}
            label {"Источник"
                select {class:"select",value:"{source}",disabled:*pending.read(),
                    onchange:move |event| {source.set(event.value());report.set(None);error.set(None);},
                    option {value:"native_storage","Native Storage · Rust Worker"}
                    option {value:"node","Electron · Compute v2"}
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
                    p { if plan.kind == "native_storage" {"Профиль Native Storage"} else {"Профиль действующей оболочки"} }
                    p { match plan.credential.as_str() {
                        "os_sealed" => "Сохранён защищённый ключ Worker.",
                        "unsealed" => "Ключ Worker сохранён без системной защиты.",
                        _ => "Ключ Worker отсутствует.",
                    } }
                    p { match plan.registration.as_str() {
                        "stored_identity_matches" => "Сохранённая регистрация соответствует ключу и pin координатора.",
                        "stored_identity_mismatch" => "Данные регистрации, ключа или pin различаются.",
                        "enrollment_missing" => "Запись регистрации отсутствует.",
                        _ => "Регистрация ждёт проверки через действующую оболочку.",
                    } }
                    if plan.writer == "busy_or_inaccessible" {
                        p {"Профиль занят или недоступен для проверки."}
                    }
                    if plan.storage_consent == Some(true) { p {"Согласие на Storage сохранено."} }
                    if plan.evaluation_consent == Some(true) { p {"Согласие на Evaluation сохранено."} }
                    if plan.paused == Some(true) { p {"Участие приостановлено."} }
                    if let Some(path) = plan.prepared_path.clone() {
                        button {class:"secondary",
                            onclick:move |_|{
                                let opened=std::env::current_exe().and_then(|exe| std::process::Command::new(exe)
                                    .arg("--profile-base").arg(&crate::options().base)
                                    .arg("--registered-profile").arg(&path).spawn());
                                if opened.is_err() {error.set(Some("Не удалось запустить Rust Workspace с выбранным профилем."));}
                            },"Подключить профиль в новом окне"}
                    } else if plan.kind=="native_storage" {
                        p {"Подтвердите перенос ключа в прежней оболочке Native Storage. После её закрытия снова проверьте профиль."}
                    } else {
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
