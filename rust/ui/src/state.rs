use crate::{
    api::{Api, Error},
    wire::*,
};
use dioxus::dioxus_core::Task;
use dioxus::prelude::*;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

const STREAM_VIEW_BYTES: usize = 192 << 10;
const HISTORY_LIMIT: usize = 17 << 20;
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

#[derive(Clone, PartialEq)]
pub struct Approval {
    pub epoch: String,
    pub chat: String,
    pub id: String,
    pub run: String,
    pub action: String,
    pub args: Rc<Value>,
    pub details_available: bool,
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

    pub(crate) fn cancel_failed(&mut self, request: &str) {
        if self.request == request {
            self.cancelling = false;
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
                if let Some((id, (action, args))) = event.id.zip(event.name.zip(event.args))
                    && args.is_object()
                {
                    self.approval = Some(Approval {
                        epoch: event.epoch,
                        chat: event.chat_id,
                        id,
                        run: event.run_id,
                        action,
                        args: Rc::new(args),
                        details_available: event.details_available,
                    });
                } else {
                    return Flow::Recover;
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

    fn acknowledge_approval(&mut self, approval: &Approval) {
        if self.approval.as_ref().is_some_and(|active| {
            active.epoch == approval.epoch
                && active.chat == approval.chat
                && active.run == approval.run
                && active.id == approval.id
        }) {
            self.approval = None;
        }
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

pub enum Notice {
    Message(String),
    Saved { chat_id: String },
}

impl Notice {
    pub fn visible(&self, selected: &str, has_pending: bool) -> Option<&str> {
        match self {
            Self::Message(text) => Some(text),
            Self::Saved { chat_id } if chat_id == selected && !has_pending => {
                Some("Ответ сохранён.")
            }
            Self::Saved { .. } => None,
        }
    }
}

#[derive(Clone, Copy)]
pub struct State {
    pub api: Signal<Option<Api>>,
    pub session: Signal<Session>,
    pub page: Signal<Page>,
    pub catalogue: Signal<Catalogue>,
    pub archive: Signal<bool>,
    pub search: Signal<Option<String>>,
    pub search_focus: Signal<u64>,
    pub offset: Signal<usize>,
    pub catalogue_ticket: Signal<u64>,
    pub selected: Signal<Selected>,
    selection_task: Signal<Option<Task>>,
    pub draft: Signal<String>,
    pub draft_edited: Signal<bool>,
    pub can_save_draft: Signal<bool>,
    pub model: Signal<String>,
    pub models: Signal<Vec<String>>,
    pub model_error: Signal<Option<String>>,
    pub agent: Signal<bool>,
    pub settings: Signal<Value>,
    pub live: Signal<Option<Live>>,
    pub pending: Signal<Option<PendingRevision>>,
    pub uploads: Signal<Vec<Attachment>>,
    pub note: Signal<Option<Notice>>,
    pub saving: Signal<bool>,
    pub side: Signal<bool>,
    pub context: Signal<bool>,
    pub notifications: Signal<bool>,
    pub theme: Signal<String>,
    pub follow: Signal<bool>,
    pub closing: Signal<bool>,
}

impl State {
    pub fn use_state(restoring: bool) -> Self {
        Self {
            api: use_signal(|| None),
            session: use_signal(Session::default),
            page: use_signal(|| Page::Chat),
            catalogue: use_signal(Catalogue::default),
            archive: use_signal(|| false),
            search: use_signal(|| None),
            search_focus: use_signal(|| 0),
            offset: use_signal(|| 0),
            catalogue_ticket: use_signal(|| 0),
            selected: use_signal(Selected::default),
            selection_task: use_signal(|| None),
            draft: use_signal(String::new),
            draft_edited: use_signal(|| false),
            can_save_draft: use_signal(|| false),
            model: use_signal(String::new),
            models: use_signal(Vec::new),
            model_error: use_signal(|| None),
            agent: use_signal(|| false),
            settings: use_signal(|| Value::Null),
            live: use_signal(|| None),
            pending: use_signal(|| None),
            uploads: use_signal(Vec::new),
            note: use_signal(|| None),
            saving: use_signal(|| false),
            side: use_signal(|| false),
            context: use_signal(|| false),
            notifications: use_signal(|| false),
            theme: use_signal(crate::theme::read),
            follow: use_signal(|| true),
            closing: use_signal(move || restoring),
        }
    }

    pub fn inform(mut self, note: impl Into<String>) {
        self.note.set(Some(Notice::Message(note.into())));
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
            Some("WORKSPACE_DRAFT_SAVE_FAILED") => {
                "Не удалось сохранить черновик. Текст остался в поле сообщения.".into()
            }
            Some("WORKSPACE_EXIT_CANCELLING") => {
                "Останавливаю текущий ответ. После остановки повторите выход.".into()
            }
            _ => error.detail,
        };
        self.inform(detail);
    }

    pub fn local(self) -> Option<Api> {
        self.api.peek().clone()
    }

    pub fn request_exit(mut self, window: dioxus_desktop::DesktopContext) {
        if *self.closing.peek() {
            return;
        }
        let api = self.local();
        let can_save_draft = *self.can_save_draft.peek();
        if (api.is_none() || !can_save_draft) && !self.draft.peek().is_empty() {
            self.inform(
                "Дождитесь локальной службы или скопируйте черновик и очистите поле, чтобы выйти.",
            );
            window.set_visible(true);
            window.set_focus();
            return;
        }
        let Some(api) = api else {
            window.set_close_behavior(dioxus_desktop::WindowCloseBehaviour::WindowCloses);
            window.close();
            return;
        };
        let epoch = self.session.peek().epoch.clone();
        let draft = can_save_draft.then(|| self.draft.peek().clone());
        self.closing.set(true);
        spawn(async move {
            let result = async {
                if let Some(draft) = draft {
                    api.post::<Value>(
                        "/api/workspace/composer-draft",
                        &json!({"epoch": epoch, "draft": draft}),
                    )
                    .await?;
                }
                api.post::<Value>("/api/workspace/exit", &json!({})).await
            }
            .await;
            match result {
                Ok(ack) if ack["epoch"] == epoch && ack["ready"] == true => {
                    if matches!(
                        tokio::task::spawn_blocking(move || api.stop()).await,
                        Ok(Ok(()))
                    ) {
                        window
                            .set_close_behavior(dioxus_desktop::WindowCloseBehaviour::WindowCloses);
                        window.close();
                        return;
                    }
                    self.inform("Служба не подтвердила завершение.");
                }
                Ok(_) => self.inform("Сохранение при выходе не подтверждено."),
                Err(error) => {
                    self.restore_pending().await;
                    self.error(error);
                }
            }
            self.closing.set(false);
            window.set_visible(true);
            window.set_focus();
        });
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
        if let Some(task) = *self.selection_task.peek() {
            task.cancel();
        }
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
        let task = spawn(async move {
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
                    if record.id == id
                        && bytes + STREAM_VIEW_BYTES * 2 + (256 << 10) <= HISTORY_LIMIT =>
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
        self.selection_task.set(Some(task));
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
        if *self.closing.peek() {
            return;
        }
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
            self.reconcile_pending();
        });
    }

    pub async fn restore_pending(self) {
        let Some(api) = self.local() else { return };
        self.restore_pending_from(&api).await;
    }

    pub async fn restore_pending_from(mut self, api: &Api) {
        let epoch = self.session.peek().epoch.clone();
        if let Ok(snapshot) = api
            .get::<PendingSnapshot>("/api/workspace/pending", &[])
            .await
            && snapshot.epoch == epoch
            && self.session.peek().epoch == epoch
        {
            if snapshot.journal_blocked {
                self.inform("Журнал восстановления требует проверки. Исходные данные сохранены.");
            }
            if let Some(pending) = snapshot.pending
                && self.pending.peek().is_none()
            {
                self.pending.set(Some(pending));
            }
        }
    }

    fn applied_save(mut self, intent: &PendingRevision, receipt: SaveReceipt) -> bool {
        if receipt.epoch != self.session.peek().epoch
            || receipt.chat_id != intent.chat_id
            || receipt.persisted_revision != intent.persistence.revision
            || !self.pending.peek().as_ref().is_some_and(|actual| {
                actual.chat_id == intent.chat_id
                    && actual.persistence.revision == intent.persistence.revision
            })
        {
            return false;
        }
        self.pending.set(None);
        self.refresh_catalogue();
        if self.selected.peek().id == intent.chat_id {
            self.load(intent.chat_id.clone(), false);
        }
        true
    }

    pub fn reconcile_pending(self) {
        let Some((api, intent)) = self.local().zip(self.pending.peek().clone()) else {
            return;
        };
        let epoch = self.session.peek().epoch.clone();
        spawn(async move {
            if let Ok(receipt) = api
                .get::<SaveReceipt>(
                    "/api/workspace/save",
                    &[
                        ("epoch", &epoch),
                        ("chatId", &intent.chat_id),
                        ("expectedRevision", &intent.persistence.revision),
                    ],
                )
                .await
            {
                self.applied_save(&intent, receipt);
            }
        });
    }

    pub fn save_pending(mut self) {
        if *self.saving.peek() || *self.closing.peek() {
            return;
        }
        let Some(api) = self.local() else {
            return;
        };
        let Some(intent) = self.pending.peek().clone() else {
            return;
        };
        let epoch = self.session.peek().epoch.clone();
        self.saving.set(true);
        spawn(async move {
            match api
                .post::<SaveReceipt>(
                    "/api/workspace/save",
                    &json!({"epoch":epoch,"chatId":intent.chat_id,"expectedRevision":intent.persistence.revision}),
                )
                .await
            {
                Ok(receipt) => {
                    if self.applied_save(&intent, receipt) {
                        self.note.set(Some(Notice::Saved { chat_id: intent.chat_id }));
                    }
                }
                Err(error) if error.is("HISTORY_CHANGED") => self.reconcile_pending(),
                Err(error) => self.error(error),
            }
            self.saving.set(false);
        });
    }

    pub fn cancel(mut self) {
        let Some(api) = self.local() else {
            return;
        };
        let Some(request) = self.live.with_mut(|value| {
            let live = value.as_mut()?;
            if live.cancelling {
                return None;
            }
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
                if let Some(live) = self.live.write().as_mut() {
                    live.cancel_failed(&request);
                }
                self.error(error);
            }
        });
    }

    pub fn approve(mut self, approval: Approval, allowed: bool) {
        if *self.closing.peek() {
            return;
        }
        let Some(api) = self.local() else {
            return;
        };
        if self.session.peek().epoch != approval.epoch
            || self
                .live
                .peek()
                .as_ref()
                .and_then(|live| live.approval.as_ref())
                != Some(&approval)
        {
            return;
        }
        spawn(async move {
            match api
                .post::<Value>(
                    "/api/approve",
                    &json!({"epoch":approval.epoch,"chatId":approval.chat,"id":approval.id,
                        "runId":approval.run,"allowed":allowed}),
                )
                .await
            {
                Ok(_) if self.session.peek().epoch == approval.epoch => {
                    self.live.with_mut(|run| {
                        if let Some(run) = run.as_mut() {
                            run.acknowledge_approval(&approval);
                        }
                    });
                }
                Ok(_) => {}
                Err(error) => self.error(error),
            }
        });
    }

    pub fn send(mut self) {
        if *self.closing.peek() {
            return;
        }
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
        let selected = self.selected.peek();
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
        let selected_id = selected.id.clone();
        let expected = selected
            .body
            .as_ref()
            .and_then(|body| body.persistence.as_ref())
            .map(|state| state.revision.clone());
        drop(selected);
        let request = format!("{}-{}", epoch, COMMAND.fetch_add(1, Ordering::Relaxed));
        self.live.set(Some(Live::new(
            request.clone(),
            selected_id.clone(),
            typed.clone(),
        )));
        spawn(async move {
            let chat = if selected_id.is_empty() {
                match api.post::<Value>("/api/chats", &json!({})).await {
                    Ok(value) => value["id"].as_str().unwrap_or_default().to_owned(),
                    Err(error) => {
                        self.live.set(None);
                        self.error(error);
                        return;
                    }
                }
            } else {
                selected_id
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
                    self.pending.set(Some(PendingRevision {
                        chat_id: chat.clone(),
                        persistence: save,
                    }));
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
                    self.pending.set(Some(PendingRevision {
                        chat_id: chat.into(),
                        persistence: Persistence {
                            revision,
                            persisted_revision: turn.persisted_revision,
                            pending: true,
                            durability: String::new(),
                        },
                    }));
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
        if chat.is_empty()
            || self.live.peek().is_some()
            || self.uploads.peek().len() >= 8
            || *self.closing.peek()
        {
            return;
        }
        let reservation = match api.reserve_bulk(crate::api::ATTACHMENT_BYTES + 1) {
            Ok(reservation) => reservation,
            Err(error) => {
                self.error(error);
                return;
            }
        };
        spawn(async move {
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
                let mut file =
                    std::fs::File::open(&path)?.take(crate::api::ATTACHMENT_BYTES as u64 + 1);
                let mut binary = Vec::new();
                file.read_to_end(&mut binary)?;
                Ok::<_, std::io::Error>(binary)
            })
            .await;
            let Ok(Ok(binary)) = binary else {
                state.inform("Файл не удалось прочитать.");
                return;
            };
            if binary.len() > crate::api::ATTACHMENT_BYTES {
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
            if state.selected.peek().id != chat || *state.closing.peek() {
                return;
            }
            let response = api.upload(&chat, &name, mime, binary).await;
            drop(reservation);
            match response {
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

    #[test]
    fn failed_cancel_releases_only_the_matching_pending_request() {
        let mut run = Live::new("job".into(), "chat".into(), "question".into());
        run.cancelling = true;
        run.cancel_failed("old");
        assert!(run.cancelling);
        run.cancel_failed("job");
        assert!(!run.cancelling);
        assert_eq!(run.user, "question");
    }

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

    #[test]
    fn late_approval_ack_cannot_clear_the_next_action() {
        let mut live = Live::new("request".into(), "chat".into(), String::new());
        let frame = |sequence, id, path| {
            serde_json::from_value(json!({
                "epoch":"epoch","chatId":"chat","runId":"run","sequence":sequence,
                "type":"approval","id":id,"name":"write_file","args":{"path":path,"content":"abc"}
            }))
            .unwrap()
        };
        assert!(matches!(
            live.apply("epoch", frame(1, "A", "first.txt")),
            Flow::Continue
        ));
        let first = live.approval.clone().unwrap();
        assert_eq!(first.args["path"], "first.txt");
        assert!(matches!(
            live.apply("epoch", frame(2, "B", "second.txt")),
            Flow::Continue
        ));
        live.acknowledge_approval(&first);
        assert_eq!(live.approval.as_ref().unwrap().args["path"], "second.txt");
        let second = live.approval.clone().unwrap();
        live.acknowledge_approval(&second);
        assert!(live.approval.is_none());
    }
}
