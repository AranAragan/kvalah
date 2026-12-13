use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

use dioxus::prelude::*;
use dioxus_desktop::{DesktopContext, WindowCloseBehaviour};
use serde_json::{Value, json};
use tokio::{sync::oneshot, time::sleep};

use crate::{
    api::Api,
    state::{Page, State},
    wire::{Attachment, PendingRevision, Session},
};

const CRASH_BURST: Duration = Duration::from_secs(10);
const MAX_HANDOFFS: u8 = 3;
const WINDOW_RETRY_DELAYS: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_millis(250),
    Duration::from_secs(1),
];
const RESTORE_TIMEOUT: Duration = Duration::from_secs(16);
const SETTLE_TIMEOUT: Duration = Duration::from_secs(45);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Default)]
struct CrashBudget {
    ready_since: Option<Instant>,
    handoffs: u8,
}

impl CrashBudget {
    fn claim(&mut self, now: Instant) -> bool {
        if self
            .ready_since
            .take()
            .is_some_and(|at| now.duration_since(at) >= CRASH_BURST)
        {
            self.handoffs = 0;
        }
        if self.handoffs == MAX_HANDOFFS {
            return false;
        }
        self.handoffs += 1;
        true
    }
}

pub struct Resume {
    api: Api,
    session: Session,
    ready: Cell<Option<oneshot::Sender<()>>>,
    budget: Rc<Cell<CrashBudget>>,
    chat_id: String,
    page: Page,
    draft: String,
    can_save_draft: bool,
    uploads: Vec<Attachment>,
    model: String,
    models: Vec<String>,
    agent: bool,
    context: bool,
    pending: Option<PendingRevision>,
    cancellation_requested: bool,
}

impl Resume {
    pub async fn restore(&self, mut state: State, window: &DesktopContext) -> Option<Api> {
        state.session.set(self.session.clone());
        state.draft.set(self.draft.clone());
        state.can_save_draft.set(self.can_save_draft);
        state.uploads.set(self.uploads.clone());
        state.models.set(self.models.clone());
        state.model.set(self.model.clone());
        state.agent.set(self.agent);
        state.page.set(self.page);
        state.context.set(self.context);
        state.pending.set(self.pending.clone());
        state.restore_pending_from(&self.api).await;

        // The predecessor keeps ownership through the readiness deadline. A late
        // or interrupted replacement must never expose a second service owner.
        self.ready.take()?.send(()).ok()?;
        let mut budget = self.budget.get();
        budget.ready_since = Some(Instant::now());
        self.budget.set(budget);
        state.api.set(Some(self.api.clone()));
        if !self.chat_id.is_empty() {
            state.load(self.chat_id.clone(), false);
        }
        if self.cancellation_requested {
            state.inform("Окно восстановлено. Для команды, ожидавшей одобрения, запрошена остановка. Её результат доступен в истории.");
        }
        state.closing.set(false);
        window.set_visible(true);
        window.set_focus();
        Some(self.api.clone())
    }
}

pub fn use_recovery(mut state: State, window: DesktopContext, resume: Option<Rc<Resume>>) {
    let budget = use_hook(|| {
        resume
            .as_ref()
            .map(|value| value.budget.clone())
            .unwrap_or_default()
    });
    let mut requested = use_signal(|| false);
    dioxus_desktop::use_webview_recovery_handler(move || {
        if let Some(resume) = &resume
            && resume.ready.take().is_some()
        {
            // This browser failed before claiming ownership. Wake the old
            // window so it can close this one and spend the next attempt.
            return;
        }
        requested.set(true);
    });
    let menu_window = window.clone();
    dioxus_desktop::use_muda_event_handler(move |event| match event.id().as_ref() {
        "workspace-recover" if !*state.closing.peek() => requested.set(true),
        "workspace-quit" => state.request_exit(menu_window.clone()),
        _ => {}
    });

    use_effect(move || {
        if !*requested.read() || *state.closing.read() {
            return;
        }
        let Some(api) = state.api.read().clone() else {
            return;
        };
        state.closing.set(true);
        let window = window.clone();
        let budget = budget.clone();
        spawn(async move {
            if recover(state, &window, api, &budget).await {
                close_window(&window);
            } else {
                // Repeated events from this predecessor have been handled.
                // A manual retry remains available after dismissing the dialog.
                requested.set(false);
                state.closing.set(false);
                window.set_visible(true);
            }
        });
    });
}

async fn recover(
    state: State,
    window: &DesktopContext,
    api: Api,
    budget: &Rc<Cell<CrashBudget>>,
) -> bool {
    loop {
        let mut current = budget.get();
        let problem = if !current.claim(Instant::now()) {
            "Слишком много сбоев окна за короткое время."
        } else {
            budget.set(current);
            match settle_active_work(state, &api).await {
                Some(cancelled) => {
                    for delay in WINDOW_RETRY_DELAYS {
                        sleep(delay).await;
                        if open_replacement(state, window, &api, budget, cancelled).await {
                            return true;
                        }
                    }
                    "Новое окно не подтвердило готовность."
                }
                None => "Текущая операция ещё не завершилась.",
            }
        };
        // The dialog is independent of the broken document and leaves the
        // existing service and its journal intact when automatic retries end.
        let choice = rfd::AsyncMessageDialog::new()
            .set_title("Восстановление окна Kvalah")
            .set_description(format!(
                "{problem} История и служба остаются доступны для восстановления."
            ))
            .set_buttons(rfd::MessageButtons::OkCancel)
            .show()
            .await;
        if choice != rfd::MessageDialogResult::Ok {
            return false;
        }
        budget.set(CrashBudget::default());
    }
}

async fn settle_active_work(mut state: State, api: &Api) -> Option<bool> {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    let mut cancel_attempts = 0;
    let mut next_cancel = Instant::now();
    loop {
        // Let an existing stream or save keep its original owner. An approval
        // prompt cannot be used after the renderer is gone. Cancel only that
        // run with its existing request ID. Never decide or replay approval.
        if state.live.peek().is_none() && !*state.saving.peek() && api.bulk_metrics().0 == 0 {
            return Some(cancel_attempts > 0);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let waiting_for_approval = state
            .live
            .peek()
            .as_ref()
            .is_some_and(|run| run.approval.is_some());
        if waiting_for_approval && cancel_attempts < 3 && now >= next_cancel {
            let request = state.live.with_mut(|value| {
                let live = value.as_mut()?;
                live.approval.as_ref()?;
                live.cancelling = true;
                Some(live.request.clone())
            });
            if let Some(request) = request {
                let result = api
                    .post_with_timeout::<Value>(
                        "/api/cancel",
                        &json!({"requestId": request}),
                        CANCEL_TIMEOUT.min(deadline.saturating_duration_since(now)),
                    )
                    .await;
                if result.is_err()
                    && let Some(live) = state.live.write().as_mut()
                {
                    live.cancel_failed(&request);
                }
                cancel_attempts += 1;
                next_cancel = Instant::now() + Duration::from_secs(1);
            }
        }
        sleep(Duration::from_millis(50)).await;
    }
}

async fn open_replacement(
    state: State,
    window: &DesktopContext,
    api: &Api,
    budget: &Rc<Cell<CrashBudget>>,
    cancellation_requested: bool,
) -> bool {
    let (ready, restored) = oneshot::channel();
    let mut dom = VirtualDom::new(crate::app);
    dom.insert_any_root_context(Box::new(Rc::new(Resume {
        api: api.clone(),
        session: state.session.peek().clone(),
        ready: Cell::new(Some(ready)),
        budget: budget.clone(),
        chat_id: state.selected.peek().id.clone(),
        page: *state.page.peek(),
        draft: state.draft.peek().clone(),
        can_save_draft: *state.can_save_draft.peek(),
        uploads: state.uploads.peek().clone(),
        model: state.model.peek().clone(),
        models: state.models.peek().clone(),
        agent: *state.agent.peek(),
        context: *state.context.peek(),
        pending: state.pending.peek().clone(),
        cancellation_requested,
    })));
    let deadline = tokio::time::Instant::now() + RESTORE_TIMEOUT;
    let Ok(Ok(replacement)) = tokio::time::timeout_at(
        deadline,
        window
            .new_recovery_window(
                dom,
                crate::window_config(),
                crate::fail_lab_recovery_window(),
            )
            .try_resolve(),
    )
    .await
    else {
        return false;
    };
    if matches!(
        tokio::time::timeout_at(deadline, restored).await,
        Ok(Ok(()))
    ) {
        true
    } else {
        close_window(&replacement);
        false
    }
}

fn close_window(window: &DesktopContext) {
    window.set_close_behavior(WindowCloseBehaviour::WindowCloses);
    window.close();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successive_replacements_share_one_crash_budget() {
        let now = Instant::now();
        let budget = Rc::new(Cell::new(CrashBudget::default()));
        for offset in [0, 125, 250] {
            let replacement = budget.clone();
            let mut current = replacement.get();
            assert!(current.claim(now + Duration::from_millis(offset)));
            current.ready_since = Some(now + Duration::from_millis(offset + 10));
            replacement.set(current);
        }
        assert!(!budget.get().claim(now + Duration::from_millis(375)));
        assert!(
            budget
                .get()
                .claim(now + Duration::from_millis(260) + CRASH_BURST)
        );
    }

    #[test]
    fn a_slow_failed_replacement_cannot_reset_the_automatic_budget() {
        let now = Instant::now();
        let mut budget = CrashBudget::default();
        for attempt in 0..u32::from(MAX_HANDOFFS) {
            assert!(budget.claim(now + SETTLE_TIMEOUT * attempt));
        }
        assert!(!budget.claim(now + SETTLE_TIMEOUT * u32::from(MAX_HANDOFFS)));
    }
}
