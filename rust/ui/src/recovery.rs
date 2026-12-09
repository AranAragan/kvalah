use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

use dioxus::prelude::*;
use dioxus_desktop::{DesktopContext, WeakDesktopContext, WindowCloseBehaviour};

use crate::{
    api::Api,
    state::{Page, State},
    wire::{Attachment, Session},
};

const RECOVERY_COOLDOWN: Duration = Duration::from_secs(10);

pub struct Resume {
    api: Api,
    session: Session,
    predecessor: WeakDesktopContext,
    last_recovery: Rc<Cell<Option<Instant>>>,
    chat_id: String,
    page: Page,
    draft: String,
    uploads: Vec<Attachment>,
    model: String,
    models: Vec<String>,
    agent: bool,
    context: bool,
}

impl Resume {
    pub async fn restore(&self, mut state: State) -> Api {
        state.session.set(self.session.clone());
        state.api.set(Some(self.api.clone()));
        state.draft.set(self.draft.clone());
        state.uploads.set(self.uploads.clone());
        state.models.set(self.models.clone());
        state.model.set(self.model.clone());
        state.agent.set(self.agent);
        state.page.set(self.page);
        state.context.set(self.context);
        state.restore_pending().await;
        if !self.chat_id.is_empty() {
            state.load(self.chat_id.clone(), false);
        }
        if let Some(window) = self.predecessor.upgrade() {
            window.set_close_behavior(WindowCloseBehaviour::WindowCloses);
            window.close();
        }
        self.api.clone()
    }
}

pub fn use_recovery(mut state: State, window: DesktopContext) -> Option<Rc<Resume>> {
    let resume = use_hook(try_consume_context::<Rc<Resume>>);
    let last_recovery = use_hook(|| {
        resume
            .as_ref()
            .map(|value| value.last_recovery.clone())
            .unwrap_or_default()
    });
    let last_requested = last_recovery.clone();
    let mut requested = use_signal(|| false);
    dioxus_desktop::use_webview_recovery_handler(move || {
        if last_requested
            .get()
            .is_none_or(|instant| instant.elapsed() >= RECOVERY_COOLDOWN)
        {
            requested.set(true);
        }
    });
    let menu_window = window.clone();
    dioxus_desktop::use_muda_event_handler(move |event| match event.id().as_ref() {
        "workspace-recover" => requested.set(true),
        "workspace-quit" => state.request_exit(menu_window.clone()),
        _ => {}
    });

    use_effect(move || {
        // Regular API calls and the save retry retain their owner until they
        // finish. A new VDOM then attaches to the same local service and epoch.
        if !*requested.read()
            || *state.closing.read()
            || state.live.read().is_some()
            || *state.saving.read()
        {
            return;
        }
        let Some(api) = state.api.read().clone() else {
            return;
        };
        state.closing.set(true);
        last_recovery.set(Some(Instant::now()));
        let mut dom = VirtualDom::new(crate::app);
        dom.insert_any_root_context(Box::new(Rc::new(Resume {
            api,
            session: state.session.peek().clone(),
            predecessor: Rc::downgrade(&window),
            last_recovery: last_recovery.clone(),
            chat_id: state.selected.peek().id.clone(),
            page: *state.page.peek(),
            draft: state.draft.peek().clone(),
            uploads: state.uploads.peek().clone(),
            model: state.model.peek().clone(),
            models: state.models.peek().clone(),
            agent: *state.agent.peek(),
            context: *state.context.peek(),
        })));
        drop(window.new_window(dom, crate::window_config()));
    });

    resume
}
