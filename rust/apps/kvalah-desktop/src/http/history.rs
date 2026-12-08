use super::{ApiError, ApiResult, App, Body, Runtime, chats, ok};
use http_body_util::BodyExt;
use hyper::{Response, StatusCode};
use kvalah_agent::store::ChatMetadata;
use serde_json::{Value, json};
use std::io;
use tokio::sync::OwnedSemaphorePermit;

const PAGE: usize = 100;
pub(super) const HISTORY_SLOTS: usize = 2;

#[derive(Default)]
pub(super) struct Progress {
    pub(super) ready: bool,
    processed: usize,
    total: Option<usize>,
    pub(super) failed: bool,
    revision: u64,
}

impl Progress {
    pub(super) fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub(super) fn document(&self, count: usize) -> Value {
        json!({"state":if self.failed {"failed"} else if self.ready {"ready"} else {"building"},
            "processed":self.processed,"total":self.total,"available":count,"revision":self.revision,
            "page_size":PAGE})
    }
}

pub(super) fn require_ready(runtime: &Runtime) -> ApiResult<()> {
    if runtime.history.ready {
        return Ok(());
    }
    let mut error = ApiError::blocked(if runtime.history.failed {
        "HISTORY_CATALOGUE_FAILED"
    } else {
        "HISTORY_CATALOGUE_BUILDING"
    });
    error.key = if runtime.history.failed {
        "history.failed"
    } else {
        "history.building"
    };
    Err(error)
}

pub(super) fn settle_dirty(app: &App, runtime: &mut Runtime) -> ApiResult<()> {
    if let Some(record) = runtime.dirty_chat.as_ref() {
        app.store
            .save(record)
            .map_err(|_| ApiError::store_failed())?;
        let record = runtime.dirty_chat.take().expect("record saved");
        update(runtime, &record);
    }
    Ok(())
}

pub(super) fn read_error(error: io::Error) -> ApiError {
    match error.kind() {
        io::ErrorKind::NotFound => ApiError::new(StatusCode::NOT_FOUND, "srv.chatNotFound"),
        io::ErrorKind::FileTooLarge => {
            let mut error = ApiError::blocked("HISTORY_RECORD_BUDGET");
            error.key = "history.recordBudget";
            error
        }
        io::ErrorKind::InvalidData => {
            let mut error = ApiError::blocked("HISTORY_RECORD_UNAVAILABLE");
            error.key = "history.recordUnavailable";
            error
        }
        _ => ApiError::store_failed(),
    }
}

pub(super) fn slot(app: &App) -> ApiResult<OwnedSemaphorePermit> {
    app.history_slots.clone().try_acquire_owned().map_err(|_| {
        let mut error = ApiError::blocked("HISTORY_BUSY");
        error.key = "history.busy";
        error
    })
}

pub(super) fn retain_slot(
    response: Response<Body>,
    permit: OwnedSemaphorePermit,
) -> Response<Body> {
    let (parts, body) = response.into_parts();
    Response::from_parts(
        parts,
        body.map_frame(move |frame| {
            let _ = &permit;
            frame
        })
        .boxed_unsync(),
    )
}

pub(super) fn page(entries: &[ChatMetadata], offset: usize) -> Vec<&Value> {
    entries
        .iter()
        .skip(offset)
        .take(PAGE)
        .map(|value| &value.summary)
        .collect()
}

pub(super) fn listing(
    app: &App,
    offset: usize,
    revision: Option<u64>,
    archive: bool,
) -> ApiResult<Response<Body>> {
    let runtime = app.runtime.lock().expect("Desktop state");
    if revision.is_some_and(|revision| revision != runtime.history.revision) {
        return Err(ApiError::blocked("HISTORY_CHANGED"));
    }
    let entries = if archive {
        &runtime.archives
    } else {
        &runtime.chats
    };
    let page = page(entries, offset);
    let next = offset.saturating_add(page.len());
    Ok(ok(
        json!({"chats":page,"next":(next<entries.len()).then_some(next),
        "history":runtime.history.document(entries.len()),"metrics":app.store.history_metrics(),
        "pinned_records":usize::from(runtime.active.is_some())+usize::from(runtime.dirty_chat.is_some()),
        "io_slots":HISTORY_SLOTS}),
    ))
}

pub(super) fn order(entries: &mut [ChatMetadata], archive: bool) {
    let key = if archive { "deletedAt" } else { "updated" };
    entries.sort_by(|a, b| {
        b.summary[key]
            .as_u64()
            .cmp(&a.summary[key].as_u64())
            .then_with(|| a.id().cmp(b.id()))
    });
}

pub(super) fn update(runtime: &mut Runtime, record: &Value) {
    let entry = ChatMetadata::from_record(record);
    if let Some(index) = runtime
        .chats
        .iter()
        .position(|previous| previous.id() == entry.id())
    {
        runtime.chats[index] = entry;
    } else {
        runtime.chats.push(entry);
    }
    order(&mut runtime.chats, false);
    runtime.history.changed();
}

pub(super) fn build(app: &App) -> io::Result<()> {
    app.store.migrate_legacy()?;
    let live = app.store.record_ids(false)?;
    let archived = app.store.record_ids(true)?;
    {
        let mut runtime = app.runtime.lock().expect("Desktop state");
        runtime.history.total = Some(live.len() + archived.len());
    }
    let live_ids: std::collections::HashSet<_> = live.iter().cloned().collect();
    for (ids, archive) in [(&live, false), (&archived, true)] {
        for batch in ids.chunks(32) {
            if app.shutdown.is_cancelled() {
                return Ok(());
            }
            let mut projected = Vec::with_capacity(batch.len());
            for id in batch {
                if archive && live_ids.contains(id) {
                    continue;
                }
                let mut row = app
                    .store
                    .metadata(id, archive)
                    .unwrap_or_else(|_| ChatMetadata::unavailable(id));
                if !archive && row.summary["taskStatus"] == "running" {
                    let recovered = (|| -> io::Result<ChatMetadata> {
                        let mut record =
                            app.store.load(id, false, kvalah_agent::store::READ_LIMIT)?;
                        record["taskStatus"] = json!("interrupted");
                        if record["workflow"].is_object()
                            && record["workflow"]["phase"] != "completed"
                        {
                            record["workflow"]["phase"] = json!("blocked");
                            kvalah_agent::workflow::mark_reports_pending(&mut record);
                        }
                        app.store.save(&record)?;
                        Ok(ChatMetadata::from_record(&record))
                    })();
                    row = recovered.unwrap_or_else(|_| ChatMetadata::unavailable(id));
                }
                projected.push(row);
            }
            let mut runtime = app.runtime.lock().expect("Desktop state");
            let entries = if archive {
                &mut runtime.archives
            } else {
                &mut runtime.chats
            };
            entries.extend(projected);
            order(entries, archive);
            runtime.history.processed += batch.len();
            runtime.history.changed();
        }
    }
    let (reports, pending) = {
        let runtime = app.runtime.lock().expect("Desktop state");
        let reports = chats::legacy_report_counts(runtime.chats.iter().chain(&runtime.archives));
        let pending = runtime
            .chats
            .iter()
            .filter(|item| item.report_pending)
            .map(|item| item.id().to_owned())
            .collect::<Vec<_>>();
        (reports, pending)
    };
    for id in pending {
        if app.shutdown.is_cancelled() {
            return Ok(());
        }
        if let Ok(mut record) = app.store.load(&id, false, kvalah_agent::store::READ_LIMIT)
            && chats::recover_report(
                &app.workspace,
                &app.profile,
                &app.store,
                &mut record,
                &reports,
            )
        {
            let mut runtime = app.runtime.lock().expect("Desktop state");
            update(&mut runtime, &record);
        }
    }
    app.runtime.lock().expect("Desktop state").history.ready = true;
    Ok(())
}
