use crate::{
    api::{Api, Error},
    wire::*,
};
use dioxus::prelude::*;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

const STREAM_VIEW_BYTES: usize = 192 << 10;
const HISTORY_LIMIT: usize = crate::api::RECORD_BYTES + STREAM_VIEW_BYTES * 2;
static COMMAND: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Chat,
    Models,
    Devices,
    Research,
    Settings,
}

impl Page {
    pub fn label(self) -> &'static str {
        match self {
            Self::Chat => "Диалоги",
            Self::Models => "Модели",
            Self::Devices => "Устройства",
            Self::Research => "Исследования",
            Self::Settings => "Настройки",
        }
    }
}

#[derive(Clone, Default)]
pub struct Selected {
    pub id: String,
    pub body: Option<Rc<Record>>,
    pub bytes: usize,
    pub ticket: u64,
    pub loading: bool,
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct Approval {
    pub id: String,
    pub run: String,
    pub action: String,
    pub detail: String,
}

pub struct Live {
    pub request: String,
    pub chat: String,
    pub run: Option<String>,
    pub sequence: u64,
    pub message: Option<String>,
    pub text: String,
    pub thinking: String,
    pub user: String,
    pub clipped: bool,
    pub cancelling: bool,
    pub approval: Option<Approval>,
}

impl Live {
    fn new(request: String, chat: String, user: String) -> Self {
        Self {
            request,
            chat,
            user,
            run: None,
            sequence: 0,
            message: None,
            text: String::new(),
            thinking: String::new(),
            clipped: false,
            cancelling: false,
            approval: None,
        }
    }

    fn apply(&mut self, epoch: &str, event: Envelope) -> Flow {
        if event.epoch != epoch
            || event.chat_id != self.chat
            || self.run.as_ref().is_some_and(|run| *run != event.run_id)
        {
            return Flow::Recover;
        }
        if event.sequence <= self.sequence {
            return Flow::Continue;
        }
        if event.sequence != self.sequence + 1 {
            return Flow::Recover;
        }
        self.run.get_or_insert(event.run_id.clone());
        self.sequence = event.sequence;
        match event.kind.as_str() {
            "start" => {
                if let Some(text) = event.user.and_then(|message| message.content) {
                    self.user = text;
                }
            }
            "assistant" | "message" => {
                self.message = event
                    .message
                    .as_ref()
                    .and_then(|message| message["id"].as_str())
                    .map(str::to_owned);
                self.text.clear();
                self.thinking.clear();
                self.clipped = false;
            }
            "delta" | "content" | "thinking"
                if event.id == self.message && self.message.is_some() =>
            {
                if let Some(text) = event.text {
                    let target = if event.kind == "thinking" {
                        &mut self.thinking
                    } else {
                        &mut self.text
                    };
                    if event.kind == "content" {
                        target.clear();
                    }
                    let left = STREAM_VIEW_BYTES.saturating_sub(target.len());
                    let visible = prefix(&text, left);
                    target.push_str(visible);
                    self.clipped |= visible.len() != text.len();
                }
            }
            "approval" => {
                if let Some(id) = event.id {
                    self.approval = Some(Approval {
                        id,
                        run: event.run_id,
                        action: event.name.unwrap_or_default(),
                        detail: event.text.unwrap_or_default().chars().take(2400).collect(),
                    });
                }
            }
            "done" | "error" => {
                let Some(persistence) = event.persistence else {
                    return Flow::Recover;
                };
                return Flow::Terminal(
                    persistence,
                    event.code,
                    event
                        .message
                        .and_then(|message| message.as_str().map(str::to_owned)),
                );
            }
            _ => {}
        }
        Flow::Continue
    }
}

enum Flow {
    Continue,
    Recover,
    Terminal(Persistence, Option<String>, Option<String>),
}

pub fn prefix(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[derive(Clone, Copy)]
pub struct State {
    pub api: Signal<Option<Api>>,
    pub session: Signal<Session>,
    pub page: Signal<Page>,
    pub catalogue: Signal<Catalogue>,
    pub archive: Signal<bool>,
    pub search: Signal<Option<String>>,
    pub offset: Signal<usize>,
    pub catalogue_ticket: Signal<u64>,
    pub selected: Signal<Selected>,
    pub draft: Signal<String>,
    pub model: Signal<String>,
    pub models: Signal<Vec<String>>,
    pub model_error: Signal<Option<String>>,
    pub agent: Signal<bool>,
    pub settings: Signal<Value>,
    pub live: Signal<Option<Live>>,
    pub pending: Signal<Option<(String, Persistence)>>,
    pub uploads: Signal<Vec<Attachment>>,
    pub note: Signal<Option<String>>,
    pub side: Signal<bool>,
    pub context: Signal<bool>,
    pub notifications: Signal<bool>,
    pub theme: Signal<String>,
    pub follow: Signal<bool>,
}

impl State {
    pub fn use_state() -> Self {
        Self {
            api: use_signal(|| None),
            session: use_signal(Session::default),
            page: use_signal(|| Page::Chat),
            catalogue: use_signal(Catalogue::default),
            archive: use_signal(|| false),
            search: use_signal(|| None),
            offset: use_signal(|| 0),
            catalogue_ticket: use_signal(|| 0),
            selected: use_signal(Selected::default),
            draft: use_signal(String::new),
            model: use_signal(String::new),
            models: use_signal(Vec::new),
            model_error: use_signal(|| None),
            agent: use_signal(|| false),
            settings: use_signal(|| Value::Null),
            live: use_signal(|| None),
            pending: use_signal(|| None),
            uploads: use_signal(Vec::new),
            note: use_signal(|| None),
            side: use_signal(|| false),
            context: use_signal(|| false),
            notifications: use_signal(|| false),
            theme: use_signal(crate::theme::read),
            follow: use_signal(|| true),
        }
    }

    pub fn inform(mut self, note: impl Into<String>) {
        self.note.set(Some(note.into()));
    }

    pub fn error(self, error: Error) {
        let detail = match error.code.as_deref() {
            Some("HISTORY_CHANGED") => {
                "История обновилась. Повторите действие с актуальной записью.".into()
            }
            Some("DESKTOP_STORE_FAILED" | "HISTORY_PENDING_SAVE") => {
                "Ответ получен, сохранить пока не удалось.".into()
            }
            Some("HISTORY_BUSY") => "История занята. Повторите после окончания чтения.".into(),
            Some("HISTORY_COUNT_BUDGET") => "Достигнут предел числа диалогов в этой папке.".into(),
            Some("HISTORY_RECORD_BUDGET") => {
                "Запись превышает лимит открытия или продолжения. Исходная запись сохранена.".into()
            }
            Some("LOCAL_WORKSPACE_CAPABILITY") => {
                "Действие недоступно в режиме локального рабочего пространства.".into()
            }
            _ => error.detail,
        };
        self.inform(detail);
    }

    pub fn local(self) -> Option<Api> {
        self.api.peek().clone()
    }

    pub fn reset_page(mut self) {
        self.offset.set(0);
        self.refresh_catalogue();
    }

    pub fn refresh_catalogue(mut self) {
        let Some(api) = self.local() else {
            return;
        };
        let ticket = self.catalogue_ticket.peek().wrapping_add(1);
        self.catalogue_ticket.set(ticket);
        let route = if *self.archive.peek() {
            "/api/trash"
        } else {
            "/api/chats/catalog"
        };
        let query = self.search.peek().clone().unwrap_or_default();
        let offset = *self.offset.peek();
        let revision = self.catalogue.peek().history.revision;
        let epoch = self.session.peek().epoch.clone();
        spawn(async move {
            let offset_text = offset.to_string();
            let revision_text = revision.to_string();
            let mut query = vec![("offset", offset_text.as_str()), ("q", query.as_str())];
            if offset > 0 {
                query.push(("revision", revision_text.as_str()));
            }
            let answer: Result<Catalogue, _> = api.get(route, &query).await;
            if *self.catalogue_ticket.peek() != ticket || self.session.peek().epoch != epoch {
                return;
            }
            match answer {
                Ok(page)
                    if page.epoch == epoch
                        && page.history.revision >= self.catalogue.peek().history.revision =>
                {
                    self.catalogue.set(page);
                }
                Ok(_) => {}
                Err(error) if error.is("HISTORY_CHANGED") && offset > 0 => self.reset_page(),
                Err(error) => self.error(error),
            }
        });
    }

    pub fn select(mut self, id: String) {
        self.page.set(Page::Chat);
        self.side.set(false);
        self.load(id, true);
    }

    pub fn load(mut self, id: String, clear_uploads: bool) {
        let Some(api) = self.local() else {
            return;
        };
        let ticket = self.selected.peek().ticket.wrapping_add(1);
        let epoch = self.session.peek().epoch.clone();
        if clear_uploads {
            self.uploads.set(Vec::new());
            self.follow.set(true);
        }
        self.selected.set(Selected {
            id: id.clone(),
            ticket,
            loading: true,
            ..Default::default()
        });
        spawn(async move {
            // Only the most recent selection is materialized by this lane.
            static DETAIL: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
            let Ok(_permit) = DETAIL.acquire().await else {
                return;
            };
            if self.selected.peek().ticket != ticket {
                return;
            }
            let received = api.record(&id).await;
            if self.selected.peek().ticket != ticket || self.session.peek().epoch != epoch {
                return;
            }
            let mut selection = self.selected.write();
            selection.loading = false;
            match received {
                Ok((record, bytes))
                    if record.id == id && bytes + STREAM_VIEW_BYTES * 2 <= HISTORY_LIMIT =>
                {
                    selection.body = Some(Rc::new(record));
                    selection.bytes = bytes;
                }
                Ok(_) => {
                    selection.error = Some("Ответ не соответствует выбранному диалогу.".into())
                }
                Err(error) => selection.error = Some(error.detail),
            }
        });
    }

    pub fn refresh_models(mut self) {
        let Some(api) = self.local() else {
            return;
        };
        spawn(async move {
            match api.get::<Value>("/api/models", &[]).await {
                Ok(value) => {
                    let names = value["models"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|model| {
                            model
                                .as_str()
                                .or_else(|| model["name"].as_str())
                                .or_else(|| model["id"].as_str())
                        })
                        .take(128)
                        .map(|name| prefix(name, 512).to_owned())
                        .collect::<Vec<_>>();
                    if !names.is_empty()
                        && (self.model.peek().is_empty() || !names.contains(&self.model.peek()))
                    {
                        self.model.set(names[0].clone());
                    }
                    self.model_error.set(None);
                    self.models.set(names);
                }
                Err(error) => self.model_error.set(Some(error.detail)),
            }
        });
    }

    pub fn create(self) {
        let Some(api) = self.local() else {
            return;
        };
        spawn(async move {
            match api.post::<Value>("/api/chats", &json!({})).await {
                Ok(value) => {
                    let mut state = self;
                    state.archive.set(false);
                    state.search.set(None);
                    state.reset_page();
                    if let Some(id) = value["id"].as_str() {
                        state.select(id.into());
                    }
                }
                Err(error) => self.error(error),
            }
        });
    }

    pub fn save_pending(mut self) {
        let Some(api) = self.local() else {
            return;
        };
        let Some((id, persistence)) = self.pending.peek().clone() else {
            return;
        };
        spawn(async move {
            match api
                .post::<Value>(
                    "/api/workspace/save",
                    &json!({"chatId":id,"expectedRevision":persistence.revision}),
                )
                .await
            {
                Ok(receipt) if receipt["persisted_revision"] == persistence.revision => {
                    self.pending.set(None);
                    self.refresh_catalogue();
                    if self.selected.peek().id == id {
                        self.load(id, false);
                    }
                    self.inform("Ответ сохранён.");
                }
                Ok(_) => self.inform("Подтверждение записи не соответствует ожидаемой версии."),
                Err(error) => self.error(error),
            }
        });
    }

    pub fn cancel(mut self) {
        let Some(api) = self.local() else {
            return;
        };
        let Some(request) = self.live.with_mut(|value| {
            let live = value.as_mut()?;
            live.cancelling = true;
            Some(live.request.clone())
        }) else {
            return;
        };
        spawn(async move {
            if let Err(error) = api
                .post::<Value>("/api/cancel", &json!({"requestId":request}))
                .await
            {
                self.error(error);
            }
        });
    }

    pub fn approve(mut self, allowed: bool) {
        let Some(api) = self.local() else {
            return;
        };
        let Some(approval) = self
            .live
            .peek()
            .as_ref()
            .and_then(|live| live.approval.clone())
        else {
            return;
        };
        spawn(async move {
            match api
                .post::<Value>(
                    "/api/approve",
                    &json!({"id":approval.id,"runId":approval.run,"allowed":allowed}),
                )
                .await
            {
                Ok(_) => self.live.with_mut(|run| {
                    if let Some(run) = run
                        .as_mut()
                        .filter(|run| run.run.as_ref() == Some(&approval.run))
                    {
                        run.approval = None;
                    }
                }),
                Err(error) => self.error(error),
            }
        });
    }

    pub fn send(mut self) {
        if self.live.peek().is_some() {
            self.cancel();
            return;
        }
        if self.pending.peek().is_some() {
            self.inform("Сохраните предыдущий ответ перед новой генерацией.");
            return;
        }
        let Some(api) = self.local() else {
            return;
        };
        let typed = self.draft.peek().clone();
        let model = self.model.peek().clone();
        let agent = *self.agent.peek();
        let epoch = self.session.peek().epoch.clone();
        let selected = self.selected.peek().clone();
        let attachments = self
            .uploads
            .peek()
            .iter()
            .map(|file| file.id.clone())
            .collect::<Vec<_>>();
        if typed.trim().is_empty() && attachments.is_empty() {
            return;
        }
        if model.is_empty() {
            self.inform("Выберите доступную модель.");
            return;
        }
        if selected.loading || (!selected.id.is_empty() && selected.body.is_none()) {
            return;
        }
        let request = format!("{}-{}", epoch, COMMAND.fetch_add(1, Ordering::Relaxed));
        self.live.set(Some(Live::new(
            request.clone(),
            selected.id.clone(),
            typed.clone(),
        )));
        spawn(async move {
            let chat = if selected.id.is_empty() {
                match api.post::<Value>("/api/chats", &json!({})).await {
                    Ok(value) => value["id"].as_str().unwrap_or_default().to_owned(),
                    Err(error) => {
                        self.live.set(None);
                        self.error(error);
                        return;
                    }
                }
            } else {
                selected.id.clone()
            };
            let cancelled = self.live.with_mut(|item| {
                let Some(live) = item.as_mut() else {
                    return true;
                };
                live.chat = chat.clone();
                live.cancelling
            });
            if cancelled || chat.is_empty() {
                self.live.set(None);
                return;
            }
            if self.selected.peek().id.is_empty() {
                self.selected.set(Selected {
                    id: chat.clone(),
                    ..Default::default()
                });
            }
            let expected = selected
                .body
                .as_ref()
                .and_then(|body| body.persistence.as_ref())
                .map(|state| state.revision.clone());
            // Do not retain a second full record through the stream.
            drop(selected);
            let payload = Command {
                epoch: &epoch,
                request_id: &request,
                chat_id: &chat,
                expected_revision: expected.as_deref(),
                text: &typed,
                model: &model,
                agent,
                attachments: &attachments,
            };
            let mut terminal = None;
            let response = api
                .stream(&payload, |event| {
                    let has_started = self
                        .live
                        .peek()
                        .as_ref()
                        .is_some_and(|live| live.run.is_some());
                    let flow = self.live.with_mut(|value| {
                        value
                            .as_mut()
                            .filter(|live| live.request == request)
                            .map_or(Flow::Recover, |live| live.apply(&epoch, event))
                    });
                    if !has_started
                        && self
                            .live
                            .peek()
                            .as_ref()
                            .is_some_and(|live| live.run.is_some())
                    {
                        if *self.draft.peek() == typed {
                            self.draft.set(String::new());
                        }
                        self.uploads.set(Vec::new());
                        if self
                            .live
                            .peek()
                            .as_ref()
                            .is_some_and(|live| live.cancelling)
                        {
                            self.cancel();
                        }
                    }
                    match flow {
                        Flow::Continue => true,
                        Flow::Recover => false,
                        Flow::Terminal(save, code, message) => {
                            terminal = Some((save, code, message));
                            false
                        }
                    }
                })
                .await;
            if let Some((save, code, message)) = terminal {
                if save.pending {
                    self.pending.set(Some((chat.clone(), save)));
                } else if code.as_deref() == Some("HISTORY_OUTPUT_LIMIT") {
                    self.inform(
                        "Достигнут лимит истории. Частичный ответ доступен для чтения и экспорта.",
                    );
                } else if let Some(message) = message {
                    self.inform(message);
                }
            } else if let Err(error) = response
                && !error.is("WORKSPACE_COMMAND_ALREADY_ACCEPTED")
                && self
                    .live
                    .peek()
                    .as_ref()
                    .is_some_and(|run| run.run.is_none())
                && error.code.is_some()
            {
                self.error(error);
            } else {
                self.reconcile(&api, &epoch, &request, &chat).await;
            }
            if self
                .live
                .peek()
                .as_ref()
                .is_some_and(|live| live.request == request)
            {
                self.live.set(None);
            }
            self.refresh_catalogue();
            if self.selected.peek().id == chat {
                self.load(chat, false);
            }
        });
    }

    async fn reconcile(mut self, api: &Api, epoch: &str, request: &str, chat: &str) {
        for attempt in 0..20 {
            let result = api
                .get::<TurnLookup>("/api/workspace/turn", &[("requestId", request)])
                .await;
            let Ok(found) = result else {
                break;
            };
            if found.epoch != epoch {
                self.inform(
                    "Сервис перезапустился. История будет восстановлена из сохранённой записи.",
                );
                return;
            }
            let Some(turn) = found.turn.filter(|turn| turn.chat == chat) else {
                break;
            };
            if turn.terminal.is_some() {
                if turn.revision != turn.persisted_revision
                    && let Some(revision) = turn.revision
                {
                    self.pending.set(Some((
                        chat.into(),
                        Persistence {
                            revision,
                            persisted_revision: turn.persisted_revision,
                            pending: true,
                        },
                    )));
                }
                return;
            }
            if attempt == 0 {
                let _ = api
                    .post::<Value>("/api/cancel", &json!({"id":turn.run}))
                    .await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        self.inform("Исход запроса ещё не подтверждён. Проверьте сохранённый диалог.");
    }

    pub fn attach(self, path: PathBuf) {
        let Some(api) = self.local() else {
            return;
        };
        let chat = self.selected.peek().id.clone();
        if chat.is_empty() || self.live.peek().is_some() || self.uploads.peek().len() >= 8 {
            return;
        }
        spawn(async move {
            use base64::Engine;
            use std::io::Read;
            let mut state = self;
            let Some(name) = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
            else {
                return;
            };
            let binary = tokio::task::spawn_blocking(move || {
                let mut file = std::fs::File::open(&path)?.take((20 << 20) + 1);
                let mut binary = Vec::new();
                file.read_to_end(&mut binary)?;
                Ok::<_, std::io::Error>(binary)
            })
            .await;
            let Ok(Ok(binary)) = binary else {
                state.inform("Файл не удалось прочитать.");
                return;
            };
            if binary.len() > 20 << 20 {
                state.inform("Размер вложения превышает 20 МиБ.");
                return;
            }
            let mime = match name.rsplit('.').next() {
                Some("png") => "image/png",
                Some("jpg" | "jpeg") => "image/jpeg",
                Some("pdf") => "application/pdf",
                Some("txt" | "md") => "text/plain",
                _ => "application/octet-stream",
            };
            let encoded = base64::engine::general_purpose::STANDARD.encode(binary);
            match api
                .post::<Attachment>(
                    "/api/upload",
                    &json!({"chatId":chat,"name":name,"mime":mime,"base64":encoded}),
                )
                .await
            {
                Ok(file) if state.selected.peek().id == chat => {
                    state.uploads.write().push(file);
                    state.load(chat, false);
                }
                Ok(_) => {}
                Err(error) => state.error(error),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(sequence: u64, run: &str, kind: &str, message: Value) -> Envelope {
        serde_json::from_value(
            json!({"epoch":"epoch","chatId":"chat","runId":run,"sequence":sequence,
            "type":kind,"id":"m","text":"δ","message":message}),
        )
        .unwrap()
    }

    #[test]
    fn stream_must_match_owner_and_sequence() {
        let mut live = Live::new("request".into(), "chat".into(), String::new());
        assert!(matches!(
            live.apply("epoch", event(1, "run", "assistant", json!({"id":"m"}))),
            Flow::Continue
        ));
        assert!(matches!(
            live.apply("epoch", event(2, "run", "delta", Value::Null)),
            Flow::Continue
        ));
        assert!(matches!(
            live.apply("epoch", event(2, "run", "delta", Value::Null)),
            Flow::Continue
        ));
        assert_eq!(live.text, "δ");
        assert!(matches!(
            live.apply("epoch", event(4, "run", "delta", Value::Null)),
            Flow::Recover
        ));
        assert!(matches!(
            live.apply("epoch", event(3, "other", "delta", Value::Null)),
            Flow::Recover
        ));
        assert!(matches!(
            live.apply("new", event(3, "run", "delta", Value::Null)),
            Flow::Recover
        ));
        assert_eq!(live.text, "δ");
    }
}
