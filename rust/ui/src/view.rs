use crate::{
    panels,
    state::{Approval, Page, State, prefix},
    wire::{ApprovalPage, Record},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use dioxus::prelude::*;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};
use serde_json::{Value, json};
use std::{rc::Rc, sync::LazyLock};

static LOGO: LazyLock<String> =
    LazyLock::new(|| uri("image/svg+xml", include_bytes!("../assets/app-icon.svg")));
pub(crate) fn uri(mime: &str, data: &[u8]) -> String {
    format!("data:{mime};base64,{}", STANDARD.encode(data))
}

fn markdown(text: &str) -> String {
    let events = Parser::new_ext(text, Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES)
        .filter_map(|event| match event {
            Event::Html(text) | Event::InlineHtml(text) => Some(Event::Text(text)),
            Event::Start(Tag::Image { .. } | Tag::Link { .. })
            | Event::End(TagEnd::Image | TagEnd::Link) => None,
            other => Some(other),
        });
    let mut result = String::new();
    html::push_html(&mut result, events);
    result
}

#[component]
pub fn Glyph(name: &'static str) -> Element {
    let path = match name {
        "chat" => "M4 5h16v12H9l-5 4z M8 9h8 M8 13h5",
        "models" => "m12 3 9 5-9 5-9-5z M3 12l9 5 9-5 M3 16l9 5 9-5",
        "devices" => "M3 4h15v11H3z M7 19h8 M10 15v4 M20 9h2v11h-5v-3",
        "research" => "M9 3h6 M10 3v7L4 20a1 1 0 001 1h14a1 1 0 001-1l-6-10V3 M7 16h10",
        "settings" => "M4 7h16 M4 17h16 M9 4v6 M15 14v6",
        "theme" => "M20 14A8 8 0 1110 4a8 8 0 0010 10z",
        "search" => "M19 19l-4-4 M16 10a6 6 0 11-12 0 6 6 0 0112 0z",
        "bell" => "M4 17h16l-2-3V9a6 6 0 00-12 0v5z M10 20h4",
        "edit" => "M12 5H5v14h14v-7 M12 12l7-7 2 2-7 7h-2z",
        "context" => "M3 4h18v16H3z M15 4v16 M17 9h2 M17 13h2",
        "menu" => "M4 6h16 M4 12h16 M4 18h16",
        "play" => "m8 5 11 7-11 7z",
        "pause" => "M9 5v14 M15 5v14",
        "send" => "M12 20V4m-6 6 6-6 6 6",
        "stop" => "M6 6h12v12H6z",
        "clip" => "m9 12 6-6a3 3 0 014 4l-8 8a4.5 4.5 0 01-6.5-6l8-8",
        "switch" => "M5 8h14l-3-3 M19 16H5l3 3",
        _ => "M5 12h14",
    };
    rsx! { svg { view_box: "0 0 24 24", "aria-hidden": "true", path { d: path } } }
}

#[component]
fn RailButton(page: Page, glyph: &'static str) -> Element {
    let mut state = use_context::<State>();
    let current = if *state.page.read() == page {
        "page"
    } else {
        "false"
    };
    rsx! { button {
        class: "icon", title: page.label(), aria_label: page.label(), aria_current: current,
        onclick: move |_| state.page.set(page), Glyph { name: glyph }
    } }
}

#[component]
fn Sidebar() -> Element {
    let mut state = use_context::<State>();
    let archive = *state.archive.read();
    let rows = state.catalogue.read();
    let selected = state.selected.read().id.clone();
    let projects = rows
        .chats
        .iter()
        .filter_map(|entry| entry.project.as_ref())
        .filter(|project| !project.path.is_empty())
        .map(|project| {
            (
                &project.path,
                project.name.as_deref().unwrap_or(&project.path),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let progress = &rows.history;
    let message = match progress.state.as_str() {
        "ready" if rows.chats.is_empty() => {
            if archive {
                "Архив пуст".into()
            } else {
                "Диалогов пока нет".into()
            }
        }
        "ready" => String::new(),
        "failed" => "Каталог не удалось открыть. Повторите загрузку.".into(),
        "partial" => "Часть истории требует восстановления. Доступные записи показаны.".into(),
        _ => format!(
            "Подготовка истории · {} / {}",
            progress.processed,
            progress
                .total
                .map(|value| value.to_string())
                .unwrap_or_else(|| "…".into())
        ),
    };
    let cursor = *state.offset.read();
    let more = rows.next;
    rsx! {
        aside { class: if *state.side.read() { "sidebar open" } else { "sidebar" }, aria_label: "История",
            header { class: "brand",
                div { class: "brand-id", img { src: LOGO.as_str(), alt: "" } "Kvalah" }
                button { class: "icon", title:"Уведомления", aria_label: "Уведомления",
                    onclick:move |_|state.notifications.toggle(), Glyph { name:"bell" } }
                button { class: "icon", title:"Поиск по названиям · Ctrl/Cmd K", aria_label:"Поиск",
                    onclick: move |_| {
                        let open=state.search.peek().is_some();
                        state.search.set((!open).then(String::new));
                        state.reset_page();
                    }, Glyph { name:"search" }
                }
            }
            button { class:"new-chat", onclick:move |_|state.create(), Glyph { name:"edit" } "Новый диалог" }
            if let Some(query) = state.search.read().as_ref() {
                input { key: "{state.search_focus.read()}", class:"search", r#type:"search",
                    aria_label:"Поиск по названиям диалогов", placeholder:"Поиск по названиям", value:"{query}",
                    onmounted:move |element|async move { let _=element.set_focus(true).await; },
                    oninput:move |event| { state.search.set(Some(prefix(&event.value(),512).into())); state.reset_page(); }
                }
            }
            div { class:"history",
                if !projects.is_empty() && !archive {
                    h2 { "Проекты" }
                    for (path, name) in projects.iter().take(6) {
                        div { key: "{path}", class:"history-message", title:"{path}", "▱  {name}" }
                    }
                }
                div { class:"history-tools",
                    h2 { if archive { "Архив" } else { "Недавние диалоги" } }
                    button { class:"quiet", onclick:move |_|{state.archive.toggle();state.reset_page();},
                        if archive { "История" } else { "Архив" }
                    }
                }
                if !message.is_empty() {
                    p { class:"history-message", role:"status", "{message}" }
                    if progress.state == "failed" {
                        button { class:"quiet", onclick:move |_|state.reset_page(), "Обновить" }
                    }
                }
                for entry in &rows.chats {
                    {
                        let id=entry.id.clone();
                        let title=entry.title.as_deref().unwrap_or("Диалог");
                        rsx! {
                            button { key: "{id}", class:"history-entry", title:"{title}",
                                aria_current: if id==selected {"true"}else{"false"},
                                onclick: move |_| {
                                    if archive { restore(state, id.clone()); } else { state.select(id.clone()); }
                                },
                                if archive { "↺  " } "{title}"
                            }
                        }
                    }
                }
                if cursor>0 || more.is_some() {
                    div { class:"page-controls",
                        button { class:"quiet", disabled:cursor==0,
                            onclick:move |_|{state.offset.set(cursor.saturating_sub(100));state.refresh_catalogue();},"Назад"}
                        button { class:"quiet", disabled:more.is_none(),
                            onclick:move |_|if let Some(next)=more{state.offset.set(next);state.refresh_catalogue();},"Далее"}
                    }
                }
            }
            crate::ustar::Mascot {}
        }
    }
}

fn restore(mut state: State, id: String) {
    if let Some(api) = state.local() {
        spawn(async move {
            match api
                .post::<Value>("/api/chats/restore", &json!({"id":id}))
                .await
            {
                Ok(_) => {
                    state.archive.set(false);
                    state.reset_page();
                    state.select(id);
                }
                Err(error) => state.error(error),
            }
        });
    }
}

fn long_text(text: &str, limit: usize, mut offsets: Signal<Vec<usize>>) -> Element {
    let page = offsets.read().len();
    let start = offsets.read().last().copied().unwrap_or_default();
    let text = text.get(start..).unwrap_or_default();
    let first = prefix(text, limit);
    let visible = if first.len() < text.len() {
        first
            .rfind('\n')
            .filter(|end| *end > limit / 2)
            .map_or(first, |end| &first[..=end])
    } else {
        first
    };
    let next = start + visible.len();
    let has_more = visible.len() < text.len();
    rsx! {
        pre {class:"readable-text", "{visible}"}
        if page>1 || has_more {
            div {class:"row-actions", aria_label:"Страницы длинного текста",
                span {class:"history-message", "Страница {page}"}
                button {class:"quiet",disabled:page<=1,
                    onclick:move |_| { offsets.write().pop(); }, "Предыдущая часть"}
                button {class:"quiet",disabled:!has_more,
                    onclick:move |_| offsets.write().push(next), "Следующая часть"}
            }
        }
    }
}

#[component]
fn MessageCard(record: Rc<Record>, index: usize) -> Element {
    let state = use_context::<State>();
    let content_pages = use_signal(|| vec![0]);
    let thinking_pages = use_signal(|| vec![0]);
    let message = &record.messages[index];
    let assistant = message.role == "assistant";
    let message_class = match message.role.as_str() {
        "assistant" => "message assistant",
        "user" => "message user",
        _ => "message activity",
    };
    let source = message.content.as_deref().unwrap_or_default();
    let large = source.len() > (32 << 10);
    let expected = message.id.clone();
    let owner = record.id.clone();
    let visible_html = if assistant && !large {
        markdown(source)
    } else {
        String::new()
    };
    rsx! {
        article { class: message_class,
            if assistant {
                div { class:"message-label", strong { "Kvalah" }
                    button { class:"quiet", onclick:move |_| {
                        let selected=state.selected.peek();
                        if let Some(text)=selected.body.as_ref().filter(|body|body.id==owner)
                            .and_then(|body|body.messages.get(index))
                            .filter(|message|message.id==expected).and_then(|message|message.content.as_ref()) {
                            match arboard::Clipboard::new().and_then(|mut clipboard|clipboard.set_text(text.as_str())) {
                                Ok(()) => state.inform("Скопировано."),
                                Err(_) => state.inform("Буфер обмена недоступен."),
                            }
                        }
                    }, "Копировать" }
                }
            }
            if large { {long_text(source,32<<10,content_pages)} }
            else if assistant { div { class:"markdown", dangerous_inner_html: visible_html } }
            else { "{source}" }
            if let Some(thought)=message.thinking.as_deref().filter(|text| !text.is_empty()) {
                details { summary { "Вычисления модели" }
                    {long_text(thought,16<<10,thinking_pages)}
                }
            }
            for file in message.attachments.iter().take(8) {
                span { key: "{file.id}", class:"chip", "{file.name}" }
            }
        }
    }
}

#[component]
fn SavedThread(record: Rc<Record>) -> Element {
    let mut pages = use_signal(|| 0usize);
    const WINDOW: usize = 12;
    let end = record.messages.len().saturating_sub(*pages.read() * WINDOW);
    let start = end.saturating_sub(WINDOW);
    rsx! {
        if start>0 || end<record.messages.len() {
            div { class:"row-actions",
                button { class:"quiet", disabled:start==0, onclick:move |_|*pages.write()+=1, "Раньше" }
                button { class:"quiet", disabled:end==record.messages.len(),
                    onclick:move |_|pages.with_mut(|value|*value=value.saturating_sub(1)), "Позже" }
            }
        }
        for index in start..end {
            MessageCard { key:"{index}", record:record.clone(), index }
        }
    }
}

#[component]
fn Thread() -> Element {
    let mut state = use_context::<State>();
    use_effect(move || {
        let running = state.live.read().as_ref().map(|stream| stream.sequence);
        if running.is_some() && *state.follow.peek() {
            dioxus_document::eval(
                "const list=document.getElementById('chat-scroll'); if(list) list.scrollTop=list.scrollHeight;",
            );
        }
    });
    let selection = state.selected.read();
    let live = state.live.read();
    let stream = live.as_ref().filter(|live| live.chat == selection.id);
    rsx! {
        section { id:"chat-scroll", class:"chat-scroll", aria_label:"Диалог",
            onscroll: move |event| {
                let viewport = f64::from(event.client_height()) + event.scroll_top();
                state.follow.set(f64::from(event.scroll_height()) - viewport < 70.0);
            },
            div { class:"thread",
                if let Some(error)=&selection.error { p { class:"banner", role:"alert", "{error}" } }
                if selection.loading { p { role:"status", class:"history-message", "Открываю диалог…" } }
                if let Some(body)=&selection.body {
                    SavedThread { key:"{selection.id}-{selection.ticket}",record:body.clone() }
                } else if stream.is_none() && !selection.loading && selection.error.is_none() {
                    div { class:"empty",
                        img { src: LOGO.as_str(), alt:"" }
                        h2 { "Чем займёмся?" }
                        p { "Выберите локальную модель и начните диалог." }
                    }
                }
                if let Some(live)=stream {
                    article { class:"message user", "{prefix(&live.user,32<<10)}" }
                    article { class:"message assistant", aria_busy:"true",
                        div { class:"message-label", strong { "Kvalah" }
                            span { if live.cancelling {"Останавливаю…"} else {"Отвечает"} }
                        }
                        if !live.thinking.is_empty() {
                            details { summary { "Вычисления модели" } pre { class:"thought", "{live.thinking}" } }
                        }
                        pre { class:"live-output", "{live.text}" }
                        if live.clipped { p { class:"history-message", "Предпросмотр ограничен. Полный текст будет доступен после сохранения." } }
                    }
                }
            }
        }
    }
}

#[component]
fn Composer() -> Element {
    let mut state = use_context::<State>();
    let busy = state.live.read().is_some();
    let send_icon = if busy { "stop" } else { "send" };
    let draft = state.draft.read();
    let selected_model = state.model.read();
    let models = state.models.read();
    let selected_model_missing = !selected_model.is_empty() && !models.contains(&selected_model);
    let disabled = !busy
        && (draft.trim().is_empty() && state.uploads.read().is_empty()
            || state.model.read().is_empty()
            || state.pending.read().is_some());
    rsx! {
        div { class:"composer-wrap",
            if let Some(pending)=state.pending.read().as_ref() {
                div { class:"root-warning",
                    div { class:"banner", role:"alert", "Ответ получен, сохранить пока не удалось."
                        if pending.persistence.durability=="recovery_journal" {
                            p {"Ответ доступен в журнале восстановления."}
                        }
                        div { class:"row-actions",
                            button { class:"secondary", onclick: { let id=pending.chat_id.clone(); move |_| state.select(id.clone()) }, "Открыть ответ" }
                            button { class:"secondary", disabled:*state.saving.read(), onclick:move |_|state.save_pending(), "Повторить сохранение" }
                        }
                    }
                }
            }
            div { class:"composer",
                textarea { aria_label:"Сообщение", placeholder:"Напишите сообщение…", value:"{draft}",
                    oninput:move|event| {
                        if !*state.closing.peek() {
                            state.draft_edited.set(true);
                            state.draft.set(prefix(&event.value(),128<<10).into());
                        }
                    },
                    onkeydown:move|event| {
                        if event.key()==Key::Enter && !event.modifiers().contains(Modifiers::SHIFT) && !event.is_composing() {
                            event.prevent_default();
                            if !busy && !disabled { state.send(); }
                        }
                    },
                }
                if !state.uploads.read().is_empty() {
                    div { class:"chips",
                        for file in state.uploads.read().iter() { span { key:"{file.id}", class:"chip", "{file.name}" } }
                    }
                }
                div { class:"composer-actions",
                    button { class:"icon", aria_label:"Добавить вложение", title:"Добавить вложение",
                        disabled:busy || state.selected.read().body.is_none(),
                        onclick:move |_| { spawn(async move {
                            if let Some(file)=rfd::AsyncFileDialog::new().pick_file().await { state.attach(file.path().to_path_buf()); }
                        }); }, Glyph { name:"clip" }
                    }
                    select { class:"select", aria_label:"Модель", value:"{selected_model}", disabled:busy,
                        onchange:move|event|state.model.set(event.value()),
                        option { value:"", selected:selected_model.is_empty(), "Выберите модель" }
                        if selected_model_missing {
                            option { value:"{selected_model}", selected:true, "{selected_model} · вне списка" }
                        }
                        for name in models.iter() {
                            option { value:"{name}", selected:*selected_model==*name, "{name}" }
                        }
                    }
                    select { class:"select", aria_label:"Режим", value:if *state.agent.read(){"agent"}else{"chat"},disabled:busy,
                        onchange:move|event|state.agent.set(event.value()=="agent"),
                        option { value:"chat", "Чат" }
                        if state.session.read().capabilities.agent { option { value:"agent", "Агент" } }
                    }
                    span { class:"label-local", "Локальный провайдер" }
                    button { class:"primary send", disabled, onclick:move |_|state.send(),
                        Glyph { name:send_icon }
                        if busy {"Стоп"} else {"Отправить"}
                    }
                }
            }
        }
    }
}

#[component]
fn ApprovalCard(approval: Approval) -> Element {
    let state = use_context::<State>();
    let mut page = use_signal(|| None::<ApprovalPage>);
    let mut offsets = use_signal(|| vec![0usize]);
    let mut loading = use_signal(|| false);
    let local_pages = use_signal(|| vec![0usize]);
    let mut requested = use_signal(|| false);
    let load_page = use_callback({
        let approval = approval.clone();
        move |(offset, backwards): (usize, bool)| {
            let Some(api) = state.local() else { return };
            if *loading.peek() {
                return;
            }
            loading.set(true);
            let approval = approval.clone();
            spawn(async move {
                let offset_value = offset.to_string();
                let result = api
                    .get::<ApprovalPage>(
                        "/api/workspace/approval",
                        &[
                            ("epoch", &approval.epoch),
                            ("chatId", &approval.chat),
                            ("runId", &approval.run),
                            ("id", &approval.id),
                            ("offset", &offset_value),
                        ],
                    )
                    .await;
                loading.set(false);
                match result {
                    Ok(value) => {
                        if backwards {
                            offsets.write().pop();
                        } else if offsets.peek().last().copied() != Some(offset) {
                            offsets.write().push(offset);
                        }
                        page.set(Some(value));
                    }
                    Err(error) => state.error(error),
                }
            });
        }
    });
    let args = approval.args.as_ref();
    let title = match approval.action.as_str() {
        "write_file" | "edit_file" | "append_file" | "apply_patch" => "Изменение файлов",
        "run_shell" => "Запуск команды",
        "filesystem_access" => "Доступ к файлам",
        "git_commit" => "Создание коммита",
        _ => approval.action.as_str(),
    };
    let target: Vec<&str> = ["path", "cwd", "command", "message", "reason"]
        .into_iter()
        .filter_map(|field| args[field].as_str().filter(|value| !value.is_empty()))
        .collect();
    let owned_title = state
        .catalogue
        .read()
        .chats
        .iter()
        .find(|row| row.id == approval.chat)
        .and_then(|row| row.title.clone())
        .unwrap_or_else(|| approval.chat.clone());
    let allowed = approval.clone();
    let shown = requested.read();
    rsx! {
        section {class:"banner approval",role:"alert",aria_label:"Запрос разрешения агента",
            strong {"{title} · {owned_title}"}
            for value in target { pre {class:"approval-target","{value}"} }
            if !*shown {
                button {class:"quiet", onclick:move |_|{
                    requested.set(true);
                    if approval.details_available {load_page.call((0,false));}
                },"Показать аргументы"}
            }
            if *shown {
                if approval.details_available {
                    if let Some(detail)=page.read().as_ref() {
                        pre {class:"readable-text","{detail.text}"}
                        div {class:"row-actions",
                            button {class:"quiet",disabled:*loading.read() || offsets.read().len()<2,
                                onclick:move |_|{
                                    let previous=offsets.peek().iter().rev().nth(1).copied();
                                    if let Some(offset)=previous {load_page.call((offset,true));}
                                },"Предыдущая часть"}
                            button {class:"quiet",disabled:*loading.read() || detail.next.is_none(),
                                onclick:{let next=detail.next;move |_|{
                                    if let Some(offset)=next {load_page.call((offset,false));}
                                }},"Следующая часть"}
                        }
                    } else if *loading.read() { p {role:"status","Открываю аргументы…"} }
                    else { button {class:"quiet",onclick:move |_|load_page.call((0,false)),"Повторить чтение"} }
                } else {
                    {long_text(&serde_json::to_string_pretty(args).unwrap_or_default(),16<<10,local_pages)}
                }
            }
            div {class:"row-actions",
                button {class:"primary", onclick:move |_|state.approve(allowed.clone(),true),"Разрешить один раз"}
                button {class:"secondary", onclick:move |_|state.approve(approval.clone(),false),"Отклонить"}
            }
        }
    }
}

fn workspace_shortcut(code: Code, key: Key) -> Code {
    if code != Code::Unidentified {
        return code;
    }
    // Some desktop input providers report characters without a physical code.
    if let Key::Character(text) = key {
        return match text.as_str() {
            "n" | "N" | "т" | "Т" => Code::KeyN,
            "k" | "K" | "л" | "Л" => Code::KeyK,
            "q" | "Q" | "й" | "Й" => Code::KeyQ,
            _ => Code::Unidentified,
        };
    }
    Code::Unidentified
}

#[component]
pub fn Workspace() -> Element {
    let mut state = use_context::<State>();
    let window = dioxus_desktop::use_window();
    let described_page = *state.page.read();
    let title = state
        .selected
        .read()
        .body
        .as_ref()
        .and_then(|body| {
            body.title
                .as_deref()
                .map(|name| prefix(name, 512).to_owned())
        })
        .unwrap_or_else(|| "Личное пространство".into());
    let approval = state
        .live
        .read()
        .as_ref()
        .and_then(|run| run.approval.clone());
    let note = state
        .note
        .read()
        .as_ref()
        .and_then(|note| note.visible(&state.selected.read().id, state.pending.read().is_some()))
        .map(str::to_owned);
    let theme = state.theme.read().clone();
    rsx! {
        div { class:"app", "data-theme":theme,
            "inert": if *state.closing.read() { Some("") } else { None },
            onkeydown:move|event| {
                if *state.closing.peek() {
                    return;
                }
                let modifiers=event.modifiers();
                if !event.is_composing() && (modifiers.contains(Modifiers::CONTROL)||modifiers.contains(Modifiers::META)) {
                    match workspace_shortcut(event.code(), event.key()) {
                        Code::KeyN=>{event.prevent_default();state.create();}
                        Code::KeyK=>{
                            event.prevent_default();
                            state.search.set(Some(String::new()));
                            state.side.set(true);
                            // Remount the field so the shortcut also focuses a search already open.
                            state.search_focus.with_mut(|focus|*focus=focus.wrapping_add(1));
                            state.reset_page();
                        }
                        Code::KeyQ if !modifiers.intersects(Modifiers::ALT | Modifiers::SHIFT) => {
                            event.prevent_default();
                            state.request_exit(window.clone());
                        }
                        _=>{}
                    }
                }
            },
            nav { class:"rail", aria_label:"Разделы",
                RailButton { page:Page::Chat,glyph:"chat" }
                RailButton { page:Page::Models,glyph:"models" }
                RailButton { page:Page::Devices,glyph:"devices" }
                div { class:"research-shortcut", RailButton { page:Page::Research,glyph:"research" } }
                div { class:"bottom",
                    button { class:"icon", title:"Переключить тему",aria_label:"Переключить тему",
                        onclick:move |_| panels::set_theme(state, if state.theme.peek().as_str()=="dark"{"light"}else{"dark"}),
                        Glyph {name:"theme"}
                    }
                    RailButton {page:Page::Settings,glyph:"settings"}
                }
            }
            Sidebar {}
            button { class:if *state.side.read(){"scrim open"}else{"scrim"}, aria_label:"Закрыть историю",onclick:move|_|state.side.set(false) }
            main { class:"workspace",
                header { class:"topbar",
                    button { class:"icon mobile", aria_label:"История диалогов", onclick:move |_|state.side.toggle(), Glyph {name:"menu"} }
                    h1 { "{described_page.label()}" }
                    if described_page==Page::Chat { span { class:"crumb","/ {title}" } }
                    div { class:"topbar-actions",
                        span { class:"mode",
                            if state.session.read().mode=="registered_storage" {"Зарегистрированный Worker"}else{"Локальное пространство"}
                        }
                        if described_page==Page::Chat {
                            button { class:"icon", title:"Контекст диалога",aria_label:"Контекст диалога",
                                aria_expanded:"{state.context.read()}",onclick:move |_|state.context.toggle(),Glyph {name:"context"} }
                        }
                    }
                }
                if let Some(approval)=approval {
                    ApprovalCard {key:"{approval.id}",approval}
                }
                div { class:"workarea",
                    if described_page==Page::Chat {
                        div { class:"center", Thread {} Composer {} }
                        if *state.context.read() { panels::ContextDrawer {} }
                    } else { panels::Screen { page:described_page } }
                }
            }
            if *state.notifications.read() || note.is_some() {
                section { class:"notice", aria_label:"Уведомления", role:"status",
                    div { class:"row-actions",
                        h2 { "Уведомления" }
                        button {class:"quiet",aria_label:"Закрыть уведомление",
                            onclick:move |_|{state.note.set(None);state.notifications.set(false);}, "×"}
                    }
                    if let Some(note)=note { p { "{note}" } } else { p { "Новых уведомлений нет." } }
                    if state.pending.read().is_some() {
                        button {class:"secondary",disabled:*state.saving.read(),onclick:move |_|state.save_pending(),"Повторить сохранение"}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_shortcuts_support_missing_codes_in_english_and_russian() {
        for (text, expected) in [
            ("n", Code::KeyN),
            ("Т", Code::KeyN),
            ("K", Code::KeyK),
            ("л", Code::KeyK),
            ("q", Code::KeyQ),
            ("й", Code::KeyQ),
            ("а", Code::Unidentified),
        ] {
            assert_eq!(
                workspace_shortcut(Code::Unidentified, Key::Character(text.into())),
                expected
            );
        }
        assert_eq!(
            workspace_shortcut(Code::KeyK, Key::Character("x".into())),
            Code::KeyK
        );
        assert_eq!(
            workspace_shortcut(Code::Unidentified, Key::Escape),
            Code::Unidentified
        );
    }

    #[test]
    fn save_notice_applies_only_to_the_confirmed_chat_without_pending_work() {
        let notice = crate::state::Notice::Saved {
            chat_id: "saved".into(),
        };
        assert_eq!(notice.visible("saved", false), Some("Ответ сохранён."));
        assert_eq!(notice.visible("different", false), None);
        assert_eq!(notice.visible("different", true), None);
        assert_eq!(notice.visible("saved", true), None);
    }

    #[test]
    fn markdown_does_not_create_privileged_navigation_or_html() {
        let value = markdown(
            "Привет\n\n```rs\nlet a = 1;\n```\n\n[open](javascript:alert(1)) <script x='0'>evil</script> ![x](http://127.0.0.1/x)",
        );
        assert!(value.contains("<pre><code"));
        assert!(value.contains("Привет"));
        assert!(!value.contains("<script") && !value.contains("href=") && !value.contains("<img"));
    }
}
