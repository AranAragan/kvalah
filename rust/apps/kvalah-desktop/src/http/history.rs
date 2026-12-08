use super::{ApiError, ApiResult, App, Body, Runtime, chats, ok};
use http_body_util::BodyExt;
use hyper::{Response, StatusCode};
use kvalah_agent::store::ChatMetadata;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io;
use tokio::sync::OwnedSemaphorePermit;

const PAGE: usize = 100;
pub(super) const HISTORY_SLOTS: usize = 2;

pub(super) struct Pending {
    pub(super) record: Value,
    pub(super) version: String,
    pub(super) preceding: Option<String>,
}

pub(super) fn revision(record: &Value) -> String {
    struct Hasher(Sha256);
    impl io::Write for Hasher {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.update(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut digest = Hasher(Sha256::new());
    serde_json::to_writer(&mut digest, record).expect("a JSON value is serializable");
    super::hex(&digest.0.finalize())
}

pub(super) fn expect_revision(record: &Value, request: &Value) -> ApiResult<()> {
    if let Some(expected) = request["expectedRevision"].as_str()
        && expected != revision(record)
    {
        return Err(ApiError::blocked("HISTORY_CHANGED"));
    }
    Ok(())
}

pub(super) fn persistence(record: &Value, pending: Option<&Pending>) -> Value {
    match pending {
        Some(item) => json!({"revision":item.version,"persisted_revision":item.preceding,
            "pending":true,"durability":"in_memory"}),
        None => {
            let version = revision(record);
            json!({"revision":version,"persisted_revision":version,"pending":false,"durability":"durable"})
        }
    }
}

pub(super) fn retry(app: &App, request: &Value) -> ApiResult<Response<Body>> {
    let _slot = slot(app)?;
    let mut runtime = app.runtime.lock().expect("Desktop state");
    let pending = runtime
        .dirty_chat
        .as_ref()
        .ok_or_else(|| ApiError::blocked("HISTORY_CHANGED"))?;
    if request["chatId"] != pending.record["id"] || request["expectedRevision"] != pending.version {
        return Err(ApiError::blocked("HISTORY_CHANGED"));
    }
    let acknowledgement =
        json!({"chatId":pending.record["id"],"persisted_revision":pending.version});
    settle_dirty(app, &mut runtime)?;
    Ok(ok(acknowledgement))
}

#[derive(Default)]
pub(super) struct Progress {
    pub(super) ready: bool,
    processed: usize,
    total: Option<usize>,
    pub(super) failed: bool,
    partial: Option<Value>,
    revision: u64,
}

impl Progress {
    pub(super) fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub(super) fn document(&self, count: usize) -> Value {
        json!({"state":if self.failed {"failed"} else if !self.ready {"building"}
            else if self.partial.is_some() {"partial"} else {"ready"},
            "processed":self.processed,"total":self.total,"available":count,"revision":self.revision,
            "page_size":PAGE,"partial":self.partial})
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
            .save(&record.record)
            .map_err(|_| ApiError::store_failed())?;
        let record = runtime.dirty_chat.take().expect("record saved");
        for turn in runtime
            .turns
            .iter_mut()
            .filter(|turn| turn.revision.as_ref() == Some(&record.version))
        {
            turn.persisted_revision = Some(record.version.clone());
        }
        update(runtime, &record.record);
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
        io::ErrorKind::StorageFull => {
            let mut error = ApiError::blocked("HISTORY_COUNT_BUDGET");
            error.detail = Some("History reached its record limit. Archive or export a record before adding another.".into());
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
    filter: &str,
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
    let filter = filter.chars().take(128).collect::<String>().to_lowercase();
    let mut matches = entries
        .iter()
        .filter(|entry| {
            filter.is_empty()
                || entry.summary["title"]
                    .as_str()
                    .is_some_and(|title| title.to_lowercase().contains(&filter))
        })
        .skip(offset);
    let page: Vec<_> = matches
        .by_ref()
        .take(PAGE)
        .map(|row| &row.summary)
        .collect();
    let next = offset.saturating_add(page.len());
    let more = matches.next().is_some();
    Ok(ok(
        json!({"epoch":app.epoch,"chats":page,"next":more.then_some(next),
        "history":runtime.history.document(entries.len()),"metrics":app.store.history_metrics(),
        "pinned_records":usize::from(runtime.active.is_some())+usize::from(runtime.dirty_chat.is_some()),
        "io_slots":HISTORY_SLOTS}),
    ))
}

pub(super) fn report_counts(
    runtime: &Runtime,
) -> std::collections::HashMap<std::path::PathBuf, usize> {
    if runtime.history.partial.is_some() {
        return std::collections::HashMap::new();
    }
    chats::legacy_report_counts(runtime.chats.iter().chain(&runtime.archives))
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
    let legacy = app.store.migrate_legacy(|| app.shutdown.is_cancelled())?;
    let (live, live_overflow) = app.store.record_index(false)?;
    let (archived, archive_overflow) = app.store.record_index(true)?;
    {
        let mut runtime = app.runtime.lock().expect("Desktop state");
        runtime.history.total = Some(live.len() + archived.len());
        if legacy.needs_recovery() || live_overflow || archive_overflow {
            runtime.history.partial = Some(json!({
                "legacy":legacy,"live_overflow":live_overflow,"archive_overflow":archive_overflow
            }));
        }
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
        let reports = report_counts(&runtime);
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
    let mut runtime = app.runtime.lock().expect("Desktop state");
    runtime.history.ready = true;
    runtime.history.changed();
    Ok(())
}
