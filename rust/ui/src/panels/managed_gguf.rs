use super::{gib, human_bytes, valid_digest};
use crate::{
    api,
    state::{Page, State},
};
use dioxus::prelude::*;
use serde_json::{Value, json};
use std::time::Duration;

const LIBRARY: &str = "/api/workspace/gguf";

#[derive(Clone, Copy)]
struct Library {
    state: State,
    snapshot: Signal<Option<Value>>,
    message: Signal<String>,
    pending: Signal<bool>,
}

impl PartialEq for Library {
    fn eq(&self, other: &Self) -> bool {
        self.snapshot == other.snapshot
    }
}

impl Library {
    async fn refresh(mut self) {
        let Some(api) = self.state.local() else {
            return;
        };
        let epoch = self.state.session.peek().epoch.clone();
        let result = api.get(LIBRARY, &[]).await;
        if self.state.session.peek().epoch != epoch {
            return;
        }
        match result {
            Ok(value) => self.snapshot.set(Some(value)),
            Err(_) => self
                .message
                .set("Хранилище GGUF временно недоступно.".into()),
        }
    }

    async fn command(mut self, action: &str, mut payload: Value, epoch: &str) {
        let Some(api) = self.state.local() else {
            return;
        };
        if *self.pending.peek() || self.state.session.peek().epoch != epoch {
            return;
        }
        self.pending.set(true);
        self.message.set(String::new());
        payload["epoch"] = json!(epoch);
        let result = api
            .post_with_timeout::<Value>(
                &format!("{LIBRARY}/{action}"),
                &payload,
                Duration::from_secs(900),
            )
            .await;
        if self.state.session.peek().epoch != epoch {
            self.pending.set(false);
            return;
        }
        match result {
            Ok(answer) => {
                if action == "unload"
                    && let Some(id) = answer["unloaded"].as_str()
                {
                    let model = format!("gguf:{id}");
                    self.state.models.write().retain(|name| name != &model);
                    if *self.state.model.peek() == model {
                        self.state.model.set(String::new());
                    }
                }
                self.message.set(
                    match action {
                        "import" => "Файл импортирован. SHA-256 записан.",
                        "verify" => "Формат файла и SHA-256 подтверждены.",
                        "load" => "Модель готова к работе в чате.",
                        "unload" => "Модель выгружена.",
                        "remove" => "Копия в профиле удалена.",
                        _ => "",
                    }
                    .into(),
                );
                self.state.refresh_models();
            }
            Err(problem) => self.message.set(error(problem)),
        }
        self.refresh().await;
        self.pending.set(false);
    }
}

fn error(problem: api::Error) -> String {
    match problem.code.as_deref() {
        Some("GGUF_MEMORY_LIMIT") => format!(
            "Модель не помещается в память. Доступно {} ГиБ, требуется {} ГиБ с резервом.",
            gib(problem.diagnostics["available_bytes"]
                .as_u64()
                .unwrap_or_default()),
            gib(problem.diagnostics["required_bytes"]
                .as_u64()
                .unwrap_or_default()),
        ),
        Some("GGUF_MEMORY_UNAVAILABLE") => {
            "Не удалось подтвердить безопасный объём свободной памяти.".into()
        }
        Some("GGUF_RUNTIME_MISSING") => "Установите локальный движок llama.cpp.".into(),
        Some("GGUF_MODEL_IN_USE") => "Завершите генерацию перед выгрузкой модели.".into(),
        Some("GGUF_CONTEXT_LIMIT") => "Выберите контекст от 512 до 8192 токенов.".into(),
        _ => "Операция с GGUF не завершилась. Проверьте файл, SHA-256 и свободное место.".into(),
    }
}

#[component]
pub(super) fn ManagedGguf() -> Element {
    let state = use_context::<State>();
    let library = Library {
        state,
        snapshot: use_signal(|| None),
        pending: use_signal(|| false),
        message: use_signal(String::new),
    };
    let mut expected = use_signal(String::new);
    let mut context = use_signal(|| 1024u32);
    use_future(move || async move {
        library.refresh().await;
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let downloading = library
                .snapshot
                .peek()
                .as_ref()
                .is_some_and(|v| v["install"]["state"] == "downloading");
            if downloading && !*library.pending.peek() {
                library.refresh().await;
            }
        }
    });
    let data = library.snapshot.read();
    let snapshot = data.as_ref().unwrap_or(&Value::Null);
    let busy = *library.pending.read();
    let ready = snapshot["runtime_ready"] == true;
    let downloading = snapshot["install"]["state"] == "downloading";
    let locked = busy || downloading || data.is_none();
    let digest = expected.read().trim().to_ascii_lowercase();
    let epoch = state.session.read().epoch.clone();
    rsx! {
        article {class:"card",
            h3 {"Локальные модели GGUF"}
            if !ready {
                p { if downloading {"Загружаем локальный движок…"} else {"Для GGUF нужен локальный движок llama.cpp (CPU)."} }
                if snapshot["install"]["state"]=="error" {
                    p { role:"alert","Не удалось установить движок. Проверьте сеть и повторите установку." }
                }
                button {class:"secondary",disabled:locked,onclick:{
                    let epoch=epoch.clone();
                    move |_|{let epoch=epoch.clone();spawn(async move{library.command("install",json!({}),&epoch).await;});}
                },"Установить движок"}
            }
            label { "Ожидаемый SHA-256 (необязательно)"
                input {value:"{expected}",maxlength:"64",autocomplete:"off",spellcheck:"false",
                    oninput:move|event|expected.set(event.value())}
            }
            button {class:"secondary",disabled:busy || (!digest.is_empty() && !valid_digest(&digest)),
                onclick:{
                    let epoch=epoch.clone();
                    move |_|{
                        let epoch=epoch.clone();
                        let digest=expected.peek().trim().to_ascii_lowercase();
                        spawn(async move {
                            if let Some(file)=rfd::AsyncFileDialog::new().add_filter("GGUF",&["gguf"]).pick_file().await {
                                library.command("import",json!({"path":file.path(),"sha256":(!digest.is_empty()).then_some(digest)}),&epoch).await;
                            }
                        });
                    }
                },"Импортировать файл"}
            label { "Контекст при загрузке"
                select {value:"{context}",onchange:move|event|if let Ok(value)=event.value().parse(){context.set(value);},
                    for size in [512,1024,2048,4096,8192] {
                        option {value:"{size}","{size} токенов"}
                    }
                }
            }
            p { role:"status", if busy {"Выполняем операцию…"} else {"{library.message.read()}"} }
            if let Some(models)=snapshot["models"].as_array() {
                if models.is_empty() {
                    p {"Импортированных моделей пока нет."}
                }
                for model in models {
                    ManagedModel {key: "{model[\"id\"]}",model:model.clone(),running:snapshot["loaded"]==model["id"],
                        library, busy, ready, context:*context.read()}
                }
            }
        }
    }
}

#[component]
fn ManagedModel(
    model: Value,
    running: bool,
    library: Library,
    busy: bool,
    ready: bool,
    context: u32,
) -> Element {
    let id = model["id"].as_str().unwrap_or_default().to_owned();
    let name = model["name"].as_str().unwrap_or("GGUF");
    let bytes = human_bytes(model["bytes"].as_u64().unwrap_or_default());
    let mut state = library.state;
    let active = state.live.read().is_some();
    rsx! {
        section {class:"card compact",
            h4 {"{name}"}
            p { "{bytes} · " if running {"Загружена"} else {"На диске"} }
            details {summary {"Контрольная сумма"} code {"{id}"}}
            if running {
                button {class:"secondary",disabled:busy || active,onclick:{
                    let id=id.clone();
                    move |_|{
                        state.model.set(format!("gguf:{id}"));
                        state.agent.set(false);
                        state.page.set(Page::Chat);
                    }
                },"Открыть в чате"}
            }
            for (action,title,disabled) in [
                ("verify","Проверить SHA-256",false),
                (if running{"unload"}else{"load"},if running{"Выгрузить"}else{"Загрузить"},active || !ready),
                ("remove","Удалить из профиля",running),
            ] {
                button {class:"secondary",disabled:busy || disabled,onclick:{
                    let id=id.clone();
                    move |_|{
                        let epoch=state.session.peek().epoch.clone();
                        let id=id.clone();
                        spawn(async move {
                            if action=="remove" && rfd::AsyncMessageDialog::new()
                                .set_title("Удалить модель")
                                .set_description("Удалить импортированную копию GGUF из этого профиля?")
                                .set_buttons(rfd::MessageButtons::YesNo).show().await != rfd::MessageDialogResult::Yes {
                                return;
                            }
                            library.command(action,json!({"id":id,"context":context}),&epoch).await;
                        });
                    }
                },"{title}"}
            }
        }
    }
}
