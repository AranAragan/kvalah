use crate::{
    panels,
    state::{Page, State, prefix},
    wire::{Message, Record},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use dioxus::prelude::*;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};
use serde_json::{Value, json};
use std::{rc::Rc, sync::LazyLock, time::Duration};

static LOGO: LazyLock<String> =
    LazyLock::new(|| uri("image/svg+xml", include_bytes!("../assets/app-icon.svg")));
static USTAR: LazyLock<Vec<String>> = LazyLock::new(|| {
    [
        &include_bytes!("../assets/ustar-00.png")[..],
        include_bytes!("../assets/ustar-01.png"),
        include_bytes!("../assets/ustar-02.png"),
        include_bytes!("../assets/ustar-03.png"),
        include_bytes!("../assets/ustar-04.png"),
        include_bytes!("../assets/ustar-05.png"),
        include_bytes!("../assets/ustar-06.png"),
        include_bytes!("../assets/ustar-07.png"),
        include_bytes!("../assets/ustar-08.png"),
        include_bytes!("../assets/ustar-09.png"),
        include_bytes!("../assets/ustar-10.png"),
        include_bytes!("../assets/ustar-11.png"),
    ]
    .iter()
    .map(|png| uri("image/png", png))
    .collect()
});

fn uri(mime: &str, data: &[u8]) -> String {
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
fn Mascot() -> Element {
    let state = use_context::<State>();
    let mut animate = use_signal(|| false);
    let mut night = use_signal(|| false);
    let mut frame = use_signal(|| 0usize);
    use_future(move || async move {
        let mut powered = false;
        let mut sample = None::<std::time::Instant>;
        loop {
            tokio::time::sleep(Duration::from_millis(if *animate.peek() {
                250
            } else {
                1500
            }))
            .await;
            if !*animate.peek() {
                continue;
            }
            if sample.is_none_or(|at| at.elapsed() > Duration::from_secs(8)) {
                powered = if let Some(api) = state.local() {
                    api.get::<Value>("/api/workspace/host", &[])
                        .await
                        .is_ok_and(|data| {
                            data["on_battery"] == false && data["power_status"] == "measured"
                        })
                } else {
                    false
                };
                sample = Some(std::time::Instant::now());
            }
            // The bridge reads compositor state only. The animation lifecycle is owned by Rust.
            let allowed = dioxus_document::eval(
                "return document.visibilityState === 'visible' && !matchMedia('(prefers-reduced-motion: reduce)').matches;",
            ).join::<bool>().await.unwrap_or(false);
            if allowed && powered {
                let next = (*frame.peek() + 1) % USTAR.len();
                frame.set(next);
            }
        }
    });
    let status = if state.live.read().is_some() {
        "Диалог в работе"
    } else {
        "Отдыхает"
    };
    let animation_icon = if *animate.read() { "pause" } else { "play" };
    rsx! {
        section { class: "mascot", aria_label: "Устар",
            div { class: "mascot-head",
                strong { "Устар" } span { "{status}" }
                button { class: "icon", aria_label: "Анимация Устара", aria_pressed: "{animate}",
                    onclick: move |_| animate.toggle(),
                    Glyph { name: animation_icon }
                }
                button { class: "icon", aria_label: "День или ночь", aria_pressed: "{night}",
                    onclick: move |_| night.toggle(), Glyph { name: "theme" }
                }
            }
            div { class: if *night.read() { "scene night" } else { "scene" },
                img { alt: "", draggable: "false", src: USTAR[*frame.read()].as_str() }
            }
        }
    }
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
                input { class:"search", r#type:"search", autofocus:true, aria_label:"Поиск по названиям диалогов",
                    placeholder:"Поиск по названиям", value:"{query}",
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
            Mascot {}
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

#[component]
fn MessageCard(message: Message, complete: bool) -> Element {
    let state = use_context::<State>();
    let assistant = message.role == "assistant";
    let message_class = match message.role.as_str() {
        "assistant" => "message assistant",
        "user" => "message user",
        _ => "message activity",
    };
    let source = message.content.as_deref().unwrap_or_default();
    let visible = prefix(source, 32 << 10);
    let truncated = visible.len() < source.len();
    let expected = message.id.clone();
    let visible_html = if assistant && complete {
        markdown(visible)
    } else {
        String::new()
    };
    rsx! {
        article { class: message_class,
            if assistant {
                div { class:"message-label", strong { "Kvalah" }
                    button { class:"quiet", onclick:move |_| {
                        let selected=state.selected.peek();
                        if let Some(text)=selected.body.as_ref().and_then(|body|body.messages.iter()
                            .find(|message|message.id == expected)).and_then(|message|message.content.as_ref()) {
                            match arboard::Clipboard::new().and_then(|mut clipboard|clipboard.set_text(text.as_str())) {
                                Ok(()) => state.inform("Скопировано."),
                                Err(_) => state.inform("Буфер обмена недоступен."),
                            }
                        }
                    }, "Копировать" }
                }
                if complete { div { class:"markdown", dangerous_inner_html: visible_html } }
                else { pre { class:"live-output", "{visible}" } }
            } else { "{visible}" }
            if truncated { p { class:"history-message", "Длинное сообщение доступно целиком при экспорте." } }
            if let Some(thought)=message.thinking.as_deref().filter(|text| !text.is_empty()) {
                details { summary { "Вычисления модели" }
                    pre { class:"thought", "{prefix(thought, 16 << 10)}" }
                }
            }
            for file in &message.attachments {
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
        for (index,message) in record.messages[start..end].iter().enumerate() {
            MessageCard { key:"{index}", message: Message{
                id:message.id.clone(),role:message.role.clone(),
                content:message.content.as_deref().map(|value|prefix(value,(32<<10)+4).into()),
                thinking:message.thinking.as_deref().map(|value|prefix(value,16<<10).into()),
                attachments:message.attachments.iter().take(8).cloned().collect(),
            },complete:true }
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
                    SavedThread { key:"{selection.id}",record:body.clone() }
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
    let disabled = !busy
        && (draft.trim().is_empty() && state.uploads.read().is_empty()
            || state.model.read().is_empty()
            || state.pending.read().is_some());
    rsx! {
        div { class:"composer-wrap",
            if let Some((id,_))=state.pending.read().as_ref() {
                div { class:"root-warning",
                    div { class:"banner", role:"alert", "Ответ получен, сохранить пока не удалось."
                        div { class:"row-actions",
                            button { class:"secondary", onclick: { let id=id.clone(); move |_| state.select(id.clone()) }, "Открыть ответ" }
                            button { class:"secondary", onclick:move |_|state.save_pending(), "Повторить сохранение" }
                        }
                    }
                }
            }
            div { class:"composer",
                textarea { aria_label:"Сообщение", placeholder:"Напишите сообщение…", value:"{draft}",
                    oninput:move|event|state.draft.set(prefix(&event.value(),128<<10).into()),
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
                    select { class:"select", aria_label:"Модель", value:"{state.model.read()}", disabled:busy,
                        onchange:move|event|state.model.set(event.value()),
                        option { value:"", "Выберите модель" }
                        for name in state.models.read().iter() { option { value:"{name}", "{name}" } }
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
pub fn Workspace() -> Element {
    let mut state = use_context::<State>();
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
    let note = state.note.read().clone();
    let theme = state.theme.read().clone();
    rsx! {
        div { class:"app", "data-theme":theme,
            onkeydown:move|event| {
                let modifiers=event.modifiers();
                if !event.is_composing() && (modifiers.contains(Modifiers::CONTROL)||modifiers.contains(Modifiers::META))
                    && let Key::Character(key)=event.key()
                {
                    match key.to_ascii_lowercase().as_str() {
                        "n"=>{event.prevent_default();state.create();}
                        "k"=>{event.prevent_default();state.search.set(Some(String::new()));state.side.set(true);state.reset_page();}
                        _=>{}
                    }
                }
            },
            nav { class:"rail", aria_label:"Разделы",
                RailButton { page:Page::Chat,glyph:"chat" }
                RailButton { page:Page::Models,glyph:"models" }
                RailButton { page:Page::Devices,glyph:"devices" }
                RailButton { page:Page::Research,glyph:"research" }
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
                        span { class:"mode", "Локальное пространство" }
                        if described_page==Page::Chat {
                            button { class:"icon", title:"Контекст диалога",aria_label:"Контекст диалога",
                                aria_expanded:"{state.context.read()}",onclick:move |_|state.context.toggle(),Glyph {name:"context"} }
                        }
                    }
                }
                if let Some(approval)=approval {
                    div { class:"banner", role:"alert",
                        strong { "Агент запрашивает разрешение · {approval.action}" }
                        p { "{approval.detail}" }
                        div { class:"row-actions",
                            button {class:"primary", onclick:move |_|state.approve(true),"Разрешить один раз"}
                            button {class:"secondary", onclick:move |_|state.approve(false),"Отклонить"}
                        }
                    }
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
                        button {class:"secondary",onclick:move |_|state.save_pending(),"Повторить сохранение"}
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
    fn markdown_does_not_create_privileged_navigation_or_html() {
        let value = markdown(
            "Привет\n\n```rs\nlet a = 1;\n```\n\n[open](javascript:alert(1)) <script x='0'>evil</script> ![x](http://127.0.0.1/x)",
        );
        assert!(value.contains("<pre><code"));
        assert!(value.contains("Привет"));
        assert!(!value.contains("<script") && !value.contains("href=") && !value.contains("<img"));
    }
}
