use super::{ApiError, ApiResult, App, Body, Runtime, clock, history, id, ok, settings};
use base64::{Engine, engine::general_purpose::STANDARD};
use hyper::{
    Response, StatusCode,
    header::{CONTENT_DISPOSITION, HeaderValue},
};
use kvalah_agent::{
    store::{ChatMetadata, ChatStore, READ_LIMIT, chat_summary},
    tools::ToolWorkspace,
};
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path};

pub fn index(runtime: &Runtime, id: &str) -> ApiResult<usize> {
    history::require_ready(runtime)?;
    runtime
        .chats
        .iter()
        .position(|chat| chat.id() == id)
        .ok_or_else(|| ApiError::bad("srv.chatNotFound"))
}

pub fn read(app: &App, route: &str, id: &str) -> ApiResult<Response<Body>> {
    let runtime = app.runtime.lock().expect("Desktop state");
    if let Some(pending) = runtime
        .dirty_chat
        .as_ref()
        .filter(|item| item.record["id"] == id)
    {
        if route == "/api/project" {
            return Err(ApiError::blocked("HISTORY_PENDING_SAVE"));
        }
        let mut view = pending.record.clone();
        view["_history"] = history::persistence(&view, Some(pending));
        return Ok(chat_reply(route, view));
    }
    // Serialize the initial disk read with terminal publication so a
    // failed writer cannot become pending after the version was selected.
    let mut chat = app
        .store
        .load(id, false, READ_LIMIT)
        .map_err(history::read_error)?;
    drop(runtime);
    if chat["workflow"]["terminalReportPending"] == true {
        let mut runtime = app.runtime.lock().expect("Desktop state");
        if let Some(pending) = runtime
            .dirty_chat
            .as_ref()
            .filter(|item| item.record["id"] == id)
        {
            if route == "/api/project" {
                return Err(ApiError::blocked("HISTORY_PENDING_SAVE"));
            }
            let mut view = pending.record.clone();
            view["_history"] = history::persistence(&view, Some(pending));
            return Ok(chat_reply(route, view));
        }
        if runtime.history.ready && runtime.active.is_none() {
            // Wait for the mutation gate, then reread the exact record.
            chat = app
                .store
                .load(id, false, READ_LIMIT)
                .map_err(history::read_error)?;
            let report_profiles = history::report_counts(&runtime);
            if recover_report(
                &app.workspace,
                &app.profile,
                &app.store,
                &mut chat,
                &report_profiles,
            ) {
                history::update(&mut runtime, &chat);
            }
        }
    }
    if route == "/api/project" {
        let runtime = app.runtime.lock().expect("Desktop state");
        let checkpoints: Vec<_> = chat["checkpoints"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .cloned()
            .collect();
        let allow = chat["project"]["path"]
            .as_str()
            .and_then(|key| runtime.settings["allowRules"][key].as_array());
        return Ok(ok(
            json!({"project":chat["project"],"workflow":chat["workflow"],"checkpoints":checkpoints,
            "allowRules":allow.cloned().unwrap_or_default()}),
        ));
    }
    if app.local_workspace {
        chat["_history"] = history::persistence(&chat, None);
    }
    Ok(chat_reply(route, chat))
}

fn chat_reply(route: &str, chat: Value) -> Response<Body> {
    let mut reply = ok(chat);
    if route == "/api/export" {
        reply.headers_mut().insert(
            CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=\"chat.json\""),
        );
    }
    reply
}

pub(super) fn legacy_report_counts<'a>(
    profiles: impl Iterator<Item = &'a ChatMetadata>,
) -> HashMap<std::path::PathBuf, usize> {
    let mut paths = HashMap::new();
    for row in profiles {
        if row.unavailable {
            return HashMap::new();
        }
        if let Some(path) = row
            .report_project
            .as_deref()
            .and_then(|path| Path::new(path).canonicalize().ok())
        {
            *paths.entry(path).or_insert(0) += 1;
        }
    }
    paths
}

pub(super) fn recover_report(
    workspace: &Path,
    profile: &Path,
    store: &ChatStore,
    chat: &mut Value,
    report_profiles: &HashMap<std::path::PathBuf, usize>,
) -> bool {
    if chat["workflow"]["terminalReportPending"] != true
        || !chat["workflow"]["managedFiles"].is_object()
    {
        return false;
    }
    let Some(project) = chat["project"]["path"]
        .as_str()
        .and_then(|path| Path::new(path).canonicalize().ok())
    else {
        return false;
    };
    let Ok(tools) = ToolWorkspace::new(workspace, profile, &project, Value::Null) else {
        return false;
    };
    let mut recovered = chat.clone();
    let legacy_unique = report_profiles.get(&project) == Some(&1);
    if tools
        .recover_workflow_reports(&mut recovered, legacy_unique)
        .is_ok()
        && recovered != *chat
        && store.save(&recovered).is_ok()
    {
        *chat = recovered;
        return true;
    }
    false
}

#[cfg(test)]
fn recover_workflow_reports(
    workspace: &Path,
    profile: &Path,
    store: &ChatStore,
    chats: &mut [Value],
) {
    let metadata = chats
        .iter()
        .map(ChatMetadata::from_record)
        .collect::<Vec<_>>();
    let mut reports = legacy_report_counts(metadata.iter());
    if let Ok(archives) = store.archived_report_projects() {
        for path in archives
            .iter()
            .filter_map(|path| Path::new(path).canonicalize().ok())
        {
            *reports.entry(path).or_insert(0) += 1;
        }
    } else {
        reports.clear();
    }
    for chat in chats.iter_mut() {
        recover_report(workspace, profile, store, chat, &reports);
    }
}

pub fn mutate(app: &App, route: &str, body: Value) -> ApiResult<Response<Body>> {
    let title = app.text("chat.new");
    let mut runtime = app.runtime.lock().expect("Desktop state");
    if runtime.closing {
        return Err(ApiError::blocked("WORKSPACE_EXIT_PREPARED"));
    }
    history::require_ready(&runtime)?;
    history::settle_dirty(app, &mut runtime)?;
    let supplied = if route == "/api/upload" || route.starts_with("/api/project/") {
        &body["chatId"]
    } else {
        &body["id"]
    };
    let chat_id = supplied.as_str().unwrap_or("");
    if route == "/api/chats" {
        let now = clock();
        let chat = json!({"id":id()?,"title":title,"model":runtime.settings["model"],"messages":[],"uploads":[],"created":now,"updated":now});
        app.store
            .create_record(&chat)
            .map_err(history::read_error)?;
        history::update(&mut runtime, &chat);
        return Ok(ok(chat));
    }
    let busy = runtime
        .active
        .as_ref()
        .is_some_and(|run| run.chat == chat_id);
    if busy {
        return Err(ApiError::bad(if route == "/api/chats/delete" {
            "srv.stopBeforeDelete"
        } else {
            "srv.stopTaskFirst"
        }));
    }
    if route == "/api/chats/restore" {
        if index(&runtime, chat_id).is_ok() {
            return Err(ApiError::bad("srv.alreadyRestored"));
        }
        let mut chat = app
            .store
            .load(chat_id, true, READ_LIMIT)
            .map_err(history::read_error)?;
        history::expect_revision(&chat, &body)?;
        chat.as_object_mut()
            .ok_or_else(ApiError::internal)?
            .remove("deletedAt");
        chat["updated"] = json!(clock());
        app.store
            .create_record(&chat)
            .map_err(history::read_error)?;
        let result = chat_summary(&chat);
        history::update(&mut runtime, &chat);
        runtime.archives.retain(|old| old.id() != chat_id);
        app.store
            .remove_record(chat_id, true)
            .map_err(|_| ApiError::internal())?;
        return Ok(ok(result));
    }
    let idx = index(&runtime, chat_id)?;
    let mut chat = app
        .store
        .load(chat_id, false, READ_LIMIT)
        .map_err(history::read_error)?;
    history::expect_revision(&chat, &body)?;
    let result = match route {
        "/api/rename" => {
            chat["title"] = json!(limit(
                body["title"]
                    .as_str()
                    .filter(|title| !title.is_empty())
                    .unwrap_or(&title),
                80
            ));
            json!({"ok":true})
        }
        "/api/chats/delete" => {
            chat["deletedAt"] = json!(clock());
            // With both copies present, the live record is authoritative.
            app.store.save_archive(&chat).map_err(history::read_error)?;
            app.store
                .remove(chat_id)
                .map_err(|_| ApiError::internal())?;
            runtime.chats.remove(idx);
            runtime.archives.retain(|old| old.id() != chat_id);
            runtime.archives.insert(0, ChatMetadata::from_record(&chat));
            runtime.history.changed();
            return Ok(ok(json!({"ok":true,"id":chat_id})));
        }
        "/api/project/open" => {
            if runtime.active.is_some() {
                return Err(ApiError::bad("srv.stopTaskFirst"));
            }
            if body["path"].is_null() {
                if let Some(fields) = chat.as_object_mut() {
                    fields.remove("project");
                    fields.remove("workflow");
                }
                json!({"project":null})
            } else {
                let (path, grant) = match settings::compatible_workspace(
                    &app.workspace,
                    body["path"].as_str().unwrap_or_default(),
                ) {
                    Ok(path) => (path, None),
                    Err(_) if app.local_workspace => {
                        let (path, grant) = super::project_scope::select(app, &chat, &body)?;
                        (path, Some(grant))
                    }
                    Err(error) => return Err(error),
                };
                let mut project = json!({"name":path.file_name().and_then(|n|n.to_str()).unwrap_or("project"),
                    "path":settings::display_path(&path),"existing":true,"created":clock(),
                    "rulesRoot":settings::display_path(&path),"git":path.join(".git").exists()});
                if let Some(grant) = grant {
                    project["folderGrant"] = json!(grant);
                }
                chat["project"] = project.clone();
                json!({"project":project})
            }
        }
        "/api/project/rules" => {
            let key = chat["project"]["path"]
                .as_str()
                .ok_or_else(|| ApiError::bad("srv.projectNotFound"))?;
            let mut settings = runtime.settings.clone();
            let rules = settings["allowRules"][key]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|rule| *rule != &body["remove"])
                .cloned()
                .collect::<Vec<_>>();
            if !settings["allowRules"].is_object() {
                settings["allowRules"] = json!({})
            }
            settings["allowRules"][key] = json!(rules);
            app.store
                .save_settings(&settings)
                .map_err(|_| ApiError::internal())?;
            runtime.settings = settings;
            return Ok(ok(json!({"allowRules":rules})));
        }
        "/api/project/undo" => {
            if runtime.active.is_some() {
                return Err(ApiError::bad("srv.stopTaskFirst"));
            }
            let mut tools = super::agent::workspace(app, &chat, &runtime.settings)?;
            let undo = tools
                .undo(&mut chat, body["changeId"].as_str().unwrap_or_default())
                .map_err(|e| ApiError {
                    detail: Some(e.to_string()),
                    ..ApiError::bad("srv.notFound")
                })?;
            chat["taskEpoch"] = json!(chat["taskEpoch"].as_u64().unwrap_or(0).saturating_add(1));
            undo
        }
        _ => return Err(ApiError::new(StatusCode::NOT_FOUND, "srv.notFound")),
    };
    app.store.save(&chat).map_err(|_| ApiError::internal())?;
    history::update(&mut runtime, &chat);
    Ok(ok(result))
}

pub fn upload(
    app: &App,
    chat_id: &str,
    prepared: super::attachments::Attachment,
) -> ApiResult<Response<Body>> {
    let mut runtime = app.runtime.lock().expect("Desktop state");
    if runtime
        .active
        .as_ref()
        .is_some_and(|run| run.chat == chat_id)
    {
        return Err(ApiError::bad("srv.stopTaskFirst"));
    }
    index(&runtime, chat_id)?;
    history::settle_dirty(app, &mut runtime)?;
    let mut chat = app
        .store
        .load(chat_id, false, READ_LIMIT)
        .map_err(history::read_error)?;
    if chat["uploads"]
        .as_array()
        .is_some_and(|items| items.len() > 100)
    {
        return Err(ApiError::bad("srv.uploadLimit"));
    }
    let super::attachments::Attachment {
        name,
        mime,
        bytes,
        image,
        text,
    } = prepared;
    let kind = if image {
        "image"
    } else if text.is_some() {
        "text"
    } else {
        "binary"
    };
    let key = id()?;
    let mut info = json!({"id":key,"name":name,"mime":mime,"size":bytes.len(),"kind":kind});
    app.store
        .attachment(&key, false, Some(STANDARD.encode(&bytes)))
        .map_err(|_| ApiError::internal())?;
    if let Some(text) = text {
        info["characters"] = json!(text.encode_utf16().count());
        app.store
            .attachment(&key, true, Some(STANDARD.encode(text)))
            .map_err(|_| ApiError::internal())?;
    }
    if !chat["uploads"].is_array() {
        chat["uploads"] = json!([])
    }
    chat["uploads"]
        .as_array_mut()
        .expect("uploads array")
        .push(info.clone());
    app.store.save(&chat).map_err(|_| ApiError::internal())?;
    history::update(&mut runtime, &chat);
    Ok(ok(info))
}

pub fn limit(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (position, ch) in text.char_indices() {
        used += ch.len_utf16();
        if used > units {
            return &text[..position];
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn reopening_repairs_pending_terminal_reports_without_replacing_a_newer_workflow() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let profile = root.path().join("profile");
        let project = workspace.join("project");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir(&profile).unwrap();
        fs::write(project.join("STATUS.md"), "user document").unwrap();
        let tools = ToolWorkspace::new(&workspace, &profile, &project, Value::Null).unwrap();
        let mut terminal = json!({"id":"verified","updated":2,"taskStatus":"completed",
            "project":{"path":project,"existing":true},"workflow":{"phase":"verify","goal":"Verify fixture","revision":0}});
        tools.save_workflow(&mut terminal).unwrap();
        let managed = project.join(".kvalah/STATUS.md");
        assert!(
            fs::read_to_string(&managed)
                .unwrap()
                .contains("Phase: verify")
        );
        kvalah_agent::workflow::finish(&mut terminal, "Verified fixture");
        kvalah_agent::workflow::mark_reports_pending(&mut terminal);
        let store = ChatStore::open(&profile).unwrap();
        store.save(&terminal).unwrap();
        let mut chats = store.list().unwrap();
        for _ in 0..2 {
            recover_workflow_reports(&workspace, &profile, &store, &mut chats);
            assert!(
                fs::read_to_string(&managed)
                    .unwrap()
                    .contains("Phase: completed")
            );
            assert!(
                store.list().unwrap()[0]["workflow"]
                    .get("terminalReportPending")
                    .is_none()
            );
        }
        let mut newer = terminal.clone();
        newer["id"] = json!("newer-workflow");
        newer["updated"] = json!(3);
        newer["taskStatus"] = json!("error");
        newer["workflow"]["phase"] = json!("blocked");
        tools.claim_workflow_reports(&mut newer).unwrap();
        tools.save_workflow(&mut newer).unwrap();
        store.save(&newer).unwrap();
        terminal["updated"] = json!(300);
        store.save(&terminal).unwrap();
        let mut chats = store.list().unwrap();
        recover_workflow_reports(&workspace, &profile, &store, &mut chats);
        assert!(
            fs::read_to_string(managed)
                .unwrap()
                .contains("Phase: blocked")
        );
        assert_eq!(
            fs::read_to_string(project.join("STATUS.md")).unwrap(),
            "user document"
        );
    }

    #[test]
    fn legacy_report_migration_retries_publication_and_chat_save_at_the_same_generation() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let profile = root.path().join("profile");
        let project = workspace.join("project");
        let managed = project.join(".kvalah");
        fs::create_dir_all(&managed).unwrap();
        fs::create_dir(&profile).unwrap();
        fs::write(project.join("STATUS.md"), "user notes").unwrap();
        let chat = json!({"id":"legacy","project":{"path":project,"existing":true},
            "workflow":{"id":"legacy-task","phase":"completed","goal":"Finish legacy workflow",
                "terminalReportPending":true,"managedFiles":{"PLAN.md":".kvalah/PLAN.md","STATUS.md":".kvalah/STATUS.md"}}});
        let store = ChatStore::open(&profile).unwrap();
        store.save(&chat).unwrap();
        let mut chats = store.list().unwrap();

        let plan = managed.join("PLAN.md");
        let status = managed.join("STATUS.md");
        fs::create_dir(&plan).unwrap();
        recover_workflow_reports(&workspace, &profile, &store, &mut chats);
        assert_eq!(chats, vec![chat.clone()]);
        assert!(!status.exists());
        let authority_dir = fs::read_dir(profile.join("workflow-report-authority"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let authority = fs::read(authority_dir.join("current.json")).unwrap();
        fs::remove_dir(&plan).unwrap();

        let record = profile.join("chats/legacy.json");
        fs::remove_file(&record).unwrap();
        fs::create_dir(&record).unwrap();
        recover_workflow_reports(&workspace, &profile, &store, &mut chats);
        assert_eq!(chats, vec![chat.clone()]);
        let published = fs::read(&status).unwrap();
        assert!(String::from_utf8_lossy(&published).contains("Phase: completed"));
        fs::remove_dir(&record).unwrap();
        store.save(&chat).unwrap();

        for _ in 0..2 {
            let reopened = ChatStore::open(&profile).unwrap();
            let mut chats = reopened.list().unwrap();
            recover_workflow_reports(&workspace, &profile, &reopened, &mut chats);
            assert_eq!(chats[0]["workflow"]["reportGeneration"], 1);
            assert!(chats[0]["workflow"]["terminalReportPending"].is_null());
            assert_eq!(fs::read(&status).unwrap(), published);
            assert_eq!(
                fs::read(authority_dir.join("current.json")).unwrap(),
                authority
            );
        }
        assert_eq!(
            fs::read_to_string(project.join("STATUS.md")).unwrap(),
            "user notes"
        );
    }

    #[test]
    fn restoring_a_superseded_chat_cannot_reclaim_reports_across_reopens() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let profile = root.path().join("profile");
        fs::create_dir(&profile).unwrap();
        let store = ChatStore::open(&profile).unwrap();
        let trash = kvalah_storage::Directory::open(&profile)
            .unwrap()
            .child("trash", true)
            .unwrap();
        let project = workspace.join("one");
        let other = workspace.join("two");
        for path in [&project, &other] {
            fs::create_dir_all(path).unwrap();
        }
        let draft = |id: &str, path: &Path, goal: &str| {
            json!({
                "id":id,"updated":10,"project":{"path":path},
                "workflow":{"id":id,"goal":goal,"phase":"verify","revision":0}
            })
        };
        let first = ToolWorkspace::new(&workspace, &profile, &project, Value::Null).unwrap();
        let second = ToolWorkspace::new(&workspace, &profile, &other, Value::Null).unwrap();
        let mut a = draft("older", &project, "Old audit");
        first.claim_workflow_reports(&mut a).unwrap();
        first.save_workflow(&mut a).unwrap();
        kvalah_agent::workflow::finish(&mut a, "Old audit");
        kvalah_agent::workflow::mark_reports_pending(&mut a);
        a["deletedAt"] = json!(9);
        let filename = "older.json".to_owned();
        store.save(&a).unwrap();
        trash
            .replace(&filename, &serde_json::to_vec(&a).unwrap())
            .unwrap();
        store.remove("older").unwrap();
        let mut b = draft("latest", &project, "New audit");
        first.claim_workflow_reports(&mut b).unwrap();
        first.save_workflow(&mut b).unwrap();
        assert!(
            b["workflow"]["reportGeneration"].as_u64() > a["workflow"]["reportGeneration"].as_u64()
        );
        let mut independent = draft("separate", &other, "Separate recovery");
        second.claim_workflow_reports(&mut independent).unwrap();
        second.save_workflow(&mut independent).unwrap();
        kvalah_agent::workflow::finish(&mut independent, "Separate recovery");
        kvalah_agent::workflow::mark_reports_pending(&mut independent);
        store.save(&b).unwrap();
        store.save(&independent).unwrap();

        a.as_object_mut().unwrap().remove("deletedAt");
        a["title"] = json!("Renamed in trash");
        a["updated"] = json!(30);
        store.save(&a).unwrap();
        trash.remove(&filename).unwrap();
        let status = project.join(".kvalah/STATUS.md");
        let status = if status.exists() {
            status
        } else {
            project.join("STATUS.md")
        };
        let current = fs::read(&status).unwrap();
        for order in [true, false] {
            let reopened = ChatStore::open(&profile).unwrap();
            let mut chats = reopened.list().unwrap();
            if order {
                chats.reverse();
            }
            recover_workflow_reports(&workspace, &profile, &reopened, &mut chats);
            assert_eq!(fs::read(&status).unwrap(), current);
            let stale = chats.iter().find(|chat| chat["id"] == "older").unwrap();
            assert_eq!(stale["workflow"]["reportAuthority"], "superseded");
            let repaired = chats.iter().find(|chat| chat["id"] == "separate").unwrap();
            assert!(repaired["workflow"]["terminalReportPending"].is_null());
        }
    }
}
