use super::{ApiError, ApiResult, App, Body, Runtime, clock, id, ok, settings};
use base64::{Engine, engine::general_purpose::STANDARD};
use hyper::{
    Response, StatusCode,
    header::{CONTENT_DISPOSITION, HeaderValue},
};
use kvalah_agent::{
    store::{ChatStore, valid_id},
    tools::ToolWorkspace,
};
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path};

const CHAT_LIMIT: u64 = 128 << 20;

pub fn summary(chat: &Value) -> Value {
    let mut summary =
        json!({"project":chat["project"],"count":chat["messages"].as_array().map_or(0,Vec::len)});
    for key in ["id", "title", "model", "created", "updated", "taskStatus"] {
        if let Some(value) = chat.get(key) {
            summary[key] = value.clone()
        }
    }
    summary
}

pub fn index(runtime: &Runtime, id: &str) -> ApiResult<usize> {
    runtime
        .chats
        .iter()
        .position(|chat| chat["id"] == id)
        .ok_or_else(|| ApiError::bad("srv.chatNotFound"))
}

pub fn read(app: &App, route: &str, id: &str) -> ApiResult<Response<Body>> {
    let mut runtime = app.runtime.lock().expect("Desktop state");
    let index = index(&runtime, id)?;
    if runtime.active.is_none() && runtime.chats[index]["workflow"]["terminalReportPending"] == true
    {
        recover_workflow_reports(&app.workspace, &app.profile, &app.store, &mut runtime.chats);
    }
    let chat = &runtime.chats[index];
    if route == "/api/project" {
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
    let mut reply = ok(chat.clone());
    if route == "/api/export" {
        reply.headers_mut().insert(
            CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=\"chat.json\""),
        );
    }
    Ok(reply)
}

pub(super) fn recover_workflow_reports(
    workspace: &Path,
    profile: &Path,
    store: &ChatStore,
    chats: &mut [Value],
) {
    if !chats
        .iter()
        .any(|chat| chat["workflow"]["terminalReportPending"] == true)
    {
        return;
    }
    let mut ordered: Vec<_> = chats.iter_mut().collect();
    ordered.sort_by_key(|chat| std::cmp::Reverse(chat["updated"].as_u64().unwrap_or(0)));
    let mut projects = HashSet::new();
    for chat in ordered {
        if !chat["workflow"]["managedFiles"].is_object() {
            continue;
        }
        let Some(path) = chat["project"]["path"].as_str() else {
            continue;
        };
        let Ok(project) = Path::new(path).canonicalize() else {
            continue;
        };
        if !projects.insert(project.clone()) || chat["workflow"]["terminalReportPending"] != true {
            continue;
        }
        let Ok(tools) = ToolWorkspace::new(workspace, profile, &project, Value::Null) else {
            continue;
        };
        let mut recovered = chat.clone();
        if tools.save_workflow(&mut recovered).is_ok() && store.save(&recovered).is_ok() {
            *chat = recovered;
        }
    }
}

fn filename(id: &str) -> ApiResult<String> {
    if !valid_id(id) {
        return Err(ApiError::bad("srv.badChatId"));
    }
    Ok(format!("{id}.json"))
}

pub fn trash_list(app: &App) -> ApiResult<Response<Body>> {
    let runtime = app.runtime.lock().expect("Desktop state");
    let trash = app
        .data
        .child("trash", true)
        .map_err(|_| ApiError::internal())?;
    let mut records = Vec::new();
    for (name, kind) in trash.entries().map_err(|_| ApiError::internal())? {
        let Some(id) = name.strip_suffix(".json").filter(|id| valid_id(id)) else {
            continue;
        };
        if kind != "file" || runtime.chats.iter().any(|chat| chat["id"] == id) {
            continue;
        }
        if let Ok(Some(bytes)) = trash.read(&name, CHAT_LIMIT)
            && let Ok(chat) = serde_json::from_slice::<Value>(&bytes)
            && chat["id"] == id
        {
            records.push(json!({"id":id,"title":chat["title"],"deletedAt":chat["deletedAt"],"messages":chat["messages"].as_array().map_or(0,Vec::len)}));
        }
    }
    records.sort_by_key(|r| std::cmp::Reverse(r["deletedAt"].as_u64()));
    Ok(ok(json!({"chats":records})))
}

pub fn mutate(app: &App, route: &str, body: Value) -> ApiResult<Response<Body>> {
    let title = app.text("chat.new");
    let mut runtime = app.runtime.lock().expect("Desktop state");
    let supplied = if route == "/api/upload" || route.starts_with("/api/project/") {
        &body["chatId"]
    } else {
        &body["id"]
    };
    let chat_id = supplied.as_str().unwrap_or("");
    if route == "/api/chats" {
        let now = clock();
        let chat = json!({"id":id()?,"title":title,"model":runtime.settings["model"],"messages":[],"uploads":[],"created":now,"updated":now});
        app.store.save(&chat).map_err(|_| ApiError::internal())?;
        runtime.chats.insert(0, chat.clone());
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
        let name = filename(chat_id)?;
        if index(&runtime, chat_id).is_ok() {
            return Err(ApiError::bad("srv.alreadyRestored"));
        }
        let trash = app
            .data
            .child("trash", true)
            .map_err(|_| ApiError::internal())?;
        let bytes = trash
            .read(&name, CHAT_LIMIT)
            .map_err(|_| ApiError::internal())?
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "srv.chatNotFound"))?;
        let mut chat: Value = serde_json::from_slice(&bytes).map_err(|_| ApiError::internal())?;
        if chat["id"] != chat_id {
            return Err(ApiError::bad("srv.badChatId"));
        }
        chat.as_object_mut()
            .ok_or_else(ApiError::internal)?
            .remove("deletedAt");
        chat["updated"] = json!(clock());
        app.store.save(&chat).map_err(|_| ApiError::internal())?;
        let result = summary(&chat);
        runtime.chats.insert(0, chat);
        trash.remove(&name).map_err(|_| ApiError::internal())?;
        return Ok(ok(result));
    }
    let idx = index(&runtime, chat_id)?;
    let mut chat = runtime.chats[idx].clone();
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
            let name = filename(chat_id)?;
            let trash = app
                .data
                .child("trash", true)
                .map_err(|_| ApiError::internal())?;
            chat["deletedAt"] = json!(clock());
            // A crash with both copies leaves the live chat authoritative until the move completes.
            trash
                .replace(&name, chat.to_string().as_bytes())
                .map_err(|_| ApiError::internal())?;
            app.store
                .remove(chat_id)
                .map_err(|_| ApiError::internal())?;
            runtime.chats.remove(idx);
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
                let path = settings::compatible_workspace(
                    &app.workspace,
                    body["path"].as_str().unwrap_or_default(),
                )?;
                let project = json!({"name":path.file_name().and_then(|n|n.to_str()).unwrap_or("project"),
                    "path":settings::display_path(&path),"existing":true,"created":clock(),
                    "rulesRoot":settings::display_path(&path),"git":path.join(".git").exists()});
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
    runtime.chats[idx] = chat;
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
    let idx = index(&runtime, chat_id)?;
    let mut chat = runtime.chats[idx].clone();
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
    runtime.chats[idx] = chat;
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
        tools.save_workflow(&mut newer).unwrap();
        store.save(&newer).unwrap();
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
}
