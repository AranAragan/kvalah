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
                p { "Локальный чат · {std::env::consts::OS} {std::env::consts::ARCH}" }
                p { if source.as_ref().is_some_and(Result::is_ok) { "Локальный сервис на связи" } else { "Ожидаю данные сервиса" } }
            }
            article {class:"card",
                h3 { "Удалённые устройства" }
                p { if state.session.read().capabilities.remote_execution {
                    "Удалённое выполнение доступно."
                } else {
                    "Этот режим использует локальный профиль. Регистрации доступны в действующей оболочке Kvalah."
                }}
                if let Some(Err(error))=source.as_ref() { p {role:"alert","{error}"} }
            }
            if let Some(devices)=devices {
                for device in devices.iter().take(64) {
                    article { class:"card", h3 {"{device_name(device)}"} p {"{device_status(device)}"} }
                }
            }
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
            article {class:"card", h3 {"Передача данных"}
                p {if caps.storage_transfer {"Доступна по политике устройства."} else {"Требуется зарегистрированный Worker."}}
            }
            article {class:"card", h3 {"Evaluation"}
                p {if caps.evaluation {"Готовность определяется по допуску и профилю."} else {"Операция недоступна в локальном режиме."}}
            }
            article {class:"card", h3 {"Доставка результата"}
                p {"Локальные диалоги сохраняются на устройстве. Для доставки подписанных вычислительных результатов требуется Worker."}
            }
            article {class:"card", h3 {"Обучение"}
                p {if caps.training {"Доступно по отдельному допуску."} else {"Недоступно в этой сборке."}}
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
                button {class:"secondary",disabled:state.live.read().is_some() || state.pending.read().is_some(),
                    onclick:move |_|{
                        let Some(api)=state.local() else { return; };
                        let window=window.clone();
                        spawn(async move {
                            match tokio::task::spawn_blocking(move||api.stop()).await {
                                Ok(Ok(()))=>window.close(),
                                Ok(Err(error))=>state.error(error),
                                Err(_)=>state.inform("Служба не подтвердила завершение."),
                            }
                        });
                    },"Выйти"}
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

#[component]
pub fn ContextDrawer() -> Element {
    let state = use_context::<State>();
    let selected = state.selected.read().body.clone();
    let mut title = use_signal(String::new);
    let mut edit = use_signal(|| None::<(Edit, String)>);
    let id = selected
        .as_ref()
        .map(|record| record.id.clone())
        .unwrap_or_default();
    let revision = selected
        .as_ref()
        .and_then(|record| record.persistence.as_ref())
        .map(|state| state.revision.clone());
    let detail = use_resource(move || {
        let current = state.selected.read().body.clone();
        async move {
            let record = current?;
            let api = state.local()?;
            api.get::<Value>("/api/project", &[("chatId", &record.id)])
                .await
                .ok()
        }
    });
    let seen = detail.read();
    let seen = seen.as_ref().and_then(Option::as_ref);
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
                        move |_|{title.set(current.clone());edit.set(Some((Edit::Rename,String::new())));}
                    },"Переименовать"}
                    button {class:"secondary",disabled:active,onclick:move |_|edit.set(Some((Edit::Archive,String::new()))),"В архив"}
                    button {class:"secondary",onclick:{let id=id.clone();move |_|export(state,id.clone())},"Экспорт"}
                }
                h3 {"Проект"}
                if let Some(project)=record.project.as_ref() { p { "{project.path}" } }
                else { p {"К диалогу пока не прикреплена папка."} }
                button {class:"secondary", disabled:active,onclick:{
                    let id=id.clone();
                    let revision=revision.clone();
                    move |_| {
                        let id=id.clone();
                        let revision=revision.clone();
                        spawn(async move {
                            if let Some(folder)=rfd::AsyncFileDialog::new().pick_folder().await {
                                change(state, "/api/project/open", json!({"chatId":id,"path":folder.path(),"expectedRevision":revision}), id, false);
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
                                let id=row["id"].as_str().unwrap_or_default().to_owned();
                                move |_|edit.set(Some((Edit::Undo,id.clone())))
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
                                let id=row["id"].as_str().unwrap_or_default().to_owned();
                                move |_|edit.set(Some((Edit::Rewind,id.clone())))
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
        if let Some((action,key))=edit.read().clone() {
            div {class:"overlay",
                section {class:"dialog",role:"dialog",aria_modal:"true",aria_label:"Изменение диалога",
                    h2 {match action {Edit::Rename=>"Новое название",Edit::Archive=>"Перенести диалог в архив?",
                        Edit::Rewind=>"Восстановить файлы из контрольной точки?", Edit::Undo=>"Отменить изменение файла?"}}
                    if action==Edit::Rename {
                        input {class:"field",aria_label:"Название",autofocus:true,value:"{title}",
                            oninput:move|event|title.set(event.value())}
                    }
                    div {class:"row-actions",
                        button {class:"primary",disabled:action==Edit::Rename && title.read().trim().is_empty(),onclick:move |_|{
                            let (route,body)=match action {
                                Edit::Rename=>("/api/rename",json!({"id":id,"title":title.peek().as_str(),"expectedRevision":revision})),
                                Edit::Archive=>("/api/chats/delete",json!({"id":id,"expectedRevision":revision})),
                                Edit::Rewind=>("/api/project/rewind",json!({"chatId":id,"checkpointId":key,"expectedRevision":revision})),
                                Edit::Undo=>("/api/project/undo",json!({"chatId":id,"changeId":key,"expectedRevision":revision})),
                            };
                            edit.set(None);
                            change(state,route,body,id.clone(),action==Edit::Archive);
                        },"Подтвердить"}
                        button {class:"secondary",onclick:move |_|edit.set(None),"Отмена"}
                    }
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
        });
    }
}

fn export(state: State, id: String) {
    if let Some(api) = state.local() {
        spawn(async move {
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
