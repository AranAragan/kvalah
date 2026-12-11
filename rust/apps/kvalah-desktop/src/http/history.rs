use super::{ApiError, ApiResult, App, Body, Runtime, chats, ok};
use http_body_util::BodyExt;
use hyper::{Response, StatusCode};
use kvalah_agent::store::ChatMetadata;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io;
use tokio::sync::OwnedSemaphorePermit;

const PAGE: usize = 100;
pub(super) const HISTORY_SLOTS: usize = 2;
const PENDING_FILE: &str = "pending-history-v1.json";
const DRAFT_FILE: &str = "composer-draft.txt";
const DRAFT_BYTES: usize = 128 << 10;
const PENDING_BYTES: u64 = kvalah_agent::store::READ_LIMIT + 4096;

#[derive(Serialize, Deserialize)]
pub(super) struct Pending {
    pub(super) record: Value,
    pub(super) version: String,
    pub(super) preceding: Option<String>,
    #[serde(skip)]
    pub(super) journaled: bool,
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
            "pending":true,"durability":if item.journaled {"recovery_journal"} else {"in_memory"}}),
        None => {
            let version = revision(record);
            json!({"revision":version,"persisted_revision":version,"pending":false,"durability":"durable"})
        }
    }
}

fn valid_revision(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn receipt(app: &App, chat: &str, version: &str) -> Response<Body> {
    ok(json!({"epoch":app.epoch,"chatId":chat,"persisted_revision":version}))
}

pub(super) fn saved(
    app: &App,
    epoch: Option<&str>,
    chat: &str,
    version: &str,
    retry: bool,
) -> ApiResult<Response<Body>> {
    if epoch.is_some_and(|epoch| app.epoch != epoch) || chat.is_empty() || !valid_revision(version)
    {
        return Err(ApiError::blocked("HISTORY_CHANGED"));
    }
    let _slot = slot(app)?;
    let mut runtime = app.runtime.lock().expect("Desktop state");
    if runtime
        .dirty_chat
        .as_ref()
        .is_some_and(|pending| pending.record["id"] == chat && pending.version == version)
    {
        if retry {
            settle_dirty(app, &mut runtime)?;
            return Ok(receipt(app, chat, version));
        }
        return Err(ApiError::blocked("HISTORY_PENDING_SAVE"));
    }
    let known = runtime
        .turns
        .iter()
        .any(|turn| turn.chat == chat && turn.persisted_revision.as_deref() == Some(version));
    let on_disk = !known
        && [false, true].into_iter().any(|archive| {
            app.store
                .load(chat, archive, kvalah_agent::store::READ_LIMIT)
                .is_ok_and(|record| revision(&record) == version)
        });
    if !known && !on_disk {
        return Err(ApiError::blocked("HISTORY_CHANGED"));
    }
    Ok(receipt(app, chat, version))
}

pub(super) fn stash(app: &App, record: &mut Pending) {
    if !record.journaled {
        record.journaled = stash_terminal(
            app,
            &record.record,
            &record.version,
            record.preceding.as_deref(),
        );
    }
}

pub(super) fn stash_terminal(
    app: &App,
    record: &Value,
    version: &str,
    preceding: Option<&str>,
) -> bool {
    #[derive(Serialize)]
    struct Journal<'a> {
        record: &'a Value,
        version: &'a str,
        preceding: Option<&'a str>,
    }
    let Ok(bytes) = serde_json::to_vec(&Journal {
        record,
        version,
        preceding,
    }) else {
        return false;
    };
    (bytes.len() as u64) <= PENDING_BYTES
        && (app.data.create(PENDING_FILE, &bytes).is_ok()
            || app
                .data
                .read(PENDING_FILE, PENDING_BYTES)
                .is_ok_and(|saved| saved.as_deref() == Some(&bytes)))
}

pub(super) fn clear_terminal(app: &App) {
    // Recovery also recognizes a journal whose exact revision is on disk.
    let _ = app.data.remove(PENDING_FILE);
}

pub(super) fn recover_pending(app: &App) -> io::Result<Option<Pending>> {
    let Some(bytes) = app
        .data
        .read(PENDING_FILE, PENDING_BYTES)
        .map_err(io::Error::other)?
    else {
        return Ok(None);
    };
    let mut pending: Pending = serde_json::from_slice(&bytes)?;
    let id = pending.record["id"]
        .as_str()
        .ok_or_else(|| io::Error::other("invalid pending history id"))?;
    if !kvalah_agent::store::valid_id(id)
        || !pending.record["messages"].is_array()
        || !pending.preceding.as_deref().is_some_and(valid_revision)
        || !valid_revision(&pending.version)
        || revision(&pending.record) != pending.version
    {
        return Err(io::Error::other("invalid pending history journal"));
    }
    match app.store.load(id, false, kvalah_agent::store::READ_LIMIT) {
        Ok(record) => {
            let current = revision(&record);
            if current == pending.version {
                let _ = app.data.remove(PENDING_FILE);
                return Ok(None);
            }
            if Some(current) != pending.preceding {
                return Err(io::Error::other("pending history parent changed"));
            }
        }
        Err(_) => {
            if app
                .store
                .load(id, true, kvalah_agent::store::READ_LIMIT)
                .is_ok()
            {
                return Err(io::Error::other("pending history parent archived"));
            }
            // The committed version must be readable before publication.
            // Retain the journal for recovery if the destination is blocked.
        }
    }
    pending.journaled = true;
    Ok(Some(pending))
}

pub(super) fn pending(app: &App) -> Response<Body> {
    let runtime = app.runtime.lock().expect("Desktop state");
    let pending = runtime.dirty_chat.as_ref().map(|item| {
        json!({
            "chatId":item.record["id"],"persistence":persistence(&item.record, Some(item)),
        })
    });
    ok(
        json!({"epoch":app.epoch,"pending":pending,"journalBlocked":runtime.history.journal_blocked}),
    )
}

pub(super) fn composer_draft(app: &App) -> Option<String> {
    let bytes = app
        .data
        .read(DRAFT_FILE, DRAFT_BYTES as u64)
        .ok()?
        .unwrap_or_default();
    String::from_utf8(bytes).ok()
}

pub(super) fn save_composer_draft(app: &App, request: &Value) -> ApiResult<Response<Body>> {
    let draft = request["draft"]
        .as_str()
        .filter(|draft| draft.len() <= DRAFT_BYTES)
        .ok_or_else(|| ApiError::bad("srv.badJson"))?;
    let runtime = app.runtime.lock().expect("Desktop state");
    if request["epoch"] != app.epoch || runtime.closing {
        return Err(ApiError::blocked("WORKSPACE_COMMAND_SCOPE"));
    }
    app.data
        .replace(DRAFT_FILE, draft.as_bytes())
        .map_err(|_| ApiError::blocked("WORKSPACE_DRAFT_SAVE_FAILED"))?;
    Ok(ok(json!({"epoch": app.epoch, "saved": true})))
}

pub(super) fn prepare_exit(app: &App) -> ApiResult<Response<Body>> {
    let mut runtime = app.runtime.lock().expect("Desktop state");
    if let Some(active) = &runtime.active {
        active.cancel.cancel();
        return Err(ApiError::blocked("WORKSPACE_EXIT_CANCELLING"));
    }
    if settle_dirty(app, &mut runtime).is_err() {
        return Err(ApiError::blocked("HISTORY_PENDING_SAVE"));
    }
    runtime.closing = true;
    Ok(ok(json!({"epoch":app.epoch,"ready":true})))
}

#[derive(Default)]
pub(super) struct Progress {
    pub(super) ready: bool,
    processed: usize,
    total: Option<usize>,
    pub(super) failed: bool,
    journal_blocked: bool,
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
        let id = record.record["id"].as_str().expect("pending chat id");
        let committed = app
            .store
            .load(id, false, kvalah_agent::store::READ_LIMIT)
            .map_err(read_error)?;
        let revision = revision(&committed);
        if revision != record.version {
            if record.preceding.as_deref() != Some(&revision) {
                return Err(ApiError::blocked("HISTORY_CHANGED"));
            }
            app.store.save(&record.record).map_err(read_error)?;
        }
        let record = runtime.dirty_chat.take().expect("record saved");
        for turn in runtime.turns.iter_mut().filter(|turn| {
            turn.chat == record.record["id"] && turn.revision.as_ref() == Some(&record.version)
        }) {
            turn.persisted_revision = Some(record.version.clone());
        }
        if record.journaled {
            let _ = app.data.remove(PENDING_FILE);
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
    let legacy = app
        .store
        .migrate_legacy_partial(|| app.shutdown.is_cancelled());
    let recovered = recover_pending(app);
    let (live, live_overflow) = app.store.record_index(false)?;
    let (archived, archive_overflow) = app.store.record_index(true)?;
    {
        let mut runtime = app.runtime.lock().expect("Desktop state");
        match recovered {
            Ok(pending) => runtime.dirty_chat = pending,
            Err(error) => {
                eprintln!("Native history journal: {error}");
                runtime.history.journal_blocked = true;
            }
        }
        runtime.history.total = Some(live.len() + archived.len());
        if legacy.needs_recovery()
            || live_overflow
            || archive_overflow
            || runtime.history.journal_blocked
        {
            runtime.history.partial = Some(json!({
                "legacy":legacy,"live_overflow":live_overflow,"archive_overflow":archive_overflow,
                "pending_journal_blocked":runtime.history.journal_blocked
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
                let owns_pending = app
                    .runtime
                    .lock()
                    .expect("Desktop state")
                    .dirty_chat
                    .as_ref()
                    .is_some_and(|pending| pending.record["id"] == id.as_str());
                if !archive && !owns_pending && row.summary["taskStatus"] == "running" {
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
            .filter(|item| {
                item.report_pending
                    && !runtime
                        .dirty_chat
                        .as_ref()
                        .is_some_and(|pending| pending.record["id"] == item.id())
            })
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
    if let Some(pending) = &runtime.dirty_chat {
        let summary = ChatMetadata::from_record(&pending.record);
        if let Some(position) = runtime
            .chats
            .iter()
            .position(|row| row.id() == summary.id())
        {
            runtime.chats[position] = summary;
        } else {
            runtime.chats.push(summary);
        }
        order(&mut runtime.chats, false);
    }
    runtime.history.ready = true;
    runtime.history.changed();
    Ok(())
}
