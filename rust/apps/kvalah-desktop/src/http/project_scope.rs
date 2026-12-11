use super::{ApiError, ApiResult, App, id};
use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Component, Path, PathBuf};

const GRANTS: &str = "workspace-folder-grants";
const GRANT_LIMIT: usize = 1024;
const GRANT_BYTES: u64 = 32 << 10;

#[derive(Serialize, Deserialize)]
struct Grant {
    chat: String,
    root: PathBuf,
    identity: (u64, u64),
}

fn unavailable() -> ApiError {
    let mut error = ApiError::blocked("PROJECT_FOLDER_AUTHORITY");
    error.detail = Some(
        "Папка проекта недоступна или её идентичность изменилась. Выберите папку повторно.".into(),
    );
    error
}

fn inspect(path: &Path) -> ApiResult<(PathBuf, Directory)> {
    if !path.is_absolute()
        || path.parent().is_none()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err(unavailable());
    }
    #[cfg(windows)]
    if path.components().next().is_none_or(|part| {
        !matches!(part, Component::Prefix(prefix) if matches!(prefix.kind(),
            std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
    }) {
        return Err(unavailable());
    }
    for ancestor in path.ancestors() {
        if ancestor.parent().is_none() {
            break;
        }
        let metadata = std::fs::symlink_metadata(ancestor).map_err(|_| unavailable())?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(unavailable());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(unavailable());
            }
        }
    }
    let root = path.canonicalize().map_err(|_| unavailable())?;
    let directory = Directory::open(&root).map_err(|_| unavailable())?;
    Ok((root, directory))
}

pub(super) fn select(app: &App, chat: &Value, request: &Value) -> ApiResult<(PathBuf, String)> {
    if !app.local_workspace
        || request["epoch"] != app.epoch
        || request["selectedFolder"] != true
        || request["expectedRevision"].as_str().is_none()
    {
        return Err(unavailable());
    }
    let path = Path::new(request["path"].as_str().ok_or_else(unavailable)?);
    let (root, directory) = inspect(path)?;
    if root.starts_with(&app.profile) || app.profile.starts_with(&root) {
        return Err(unavailable());
    }
    if chat["workflow"].is_object()
        && chat["project"]["path"] != super::settings::display_path(&root)
    {
        let mut error = ApiError::blocked("PROJECT_FOLDER_HAS_WORKFLOW");
        error.detail=Some("У диалога уже есть история работы с другой папкой. Откройте новую папку в отдельном диалоге.".into());
        return Err(error);
    }
    let identity = directory.identity().map_err(|_| unavailable())?;
    if let Some(key) = chat["project"]["folderGrant"].as_str()
        && let Ok((previous, before)) = open(app, chat)
        && previous == root
        && before.identity().is_ok_and(|value| value == identity)
    {
        return Ok((root, key.to_owned()));
    }
    if chat["project"]["folderGrant"].is_string() && chat["workflow"].is_object() {
        return Err(unavailable());
    }
    let store = app
        .data
        .child(GRANTS, true)
        .map_err(|_| ApiError::store_failed())?;
    if store.entries_bounded(GRANT_LIMIT - 1).is_err() {
        return Err(ApiError::blocked("PROJECT_FOLDER_GRANT_LIMIT"));
    }
    let key = id()?;
    let grant = Grant {
        chat: chat["id"].as_str().ok_or_else(unavailable)?.to_owned(),
        root: root.clone(),
        identity,
    };
    let bytes = serde_json::to_vec(&grant).map_err(|_| unavailable())?;
    if bytes.len() as u64 > GRANT_BYTES {
        return Err(unavailable());
    }
    store
        .create(&key, &bytes)
        .map_err(|_| ApiError::store_failed())?;
    Ok((root, key))
}

pub(super) fn open(app: &App, chat: &Value) -> ApiResult<(PathBuf, Directory)> {
    let key = chat["project"]["folderGrant"]
        .as_str()
        .filter(|key| kvalah_agent::store::valid_id(key))
        .ok_or_else(unavailable)?;
    if !app.local_workspace {
        return Err(unavailable());
    }
    let store = app.data.child(GRANTS, false).map_err(|_| unavailable())?;
    let bytes = store
        .read(key, GRANT_BYTES)
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)?;
    let grant: Grant = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
    if chat["id"] != grant.chat
        || chat["project"]["path"] != super::settings::display_path(&grant.root)
    {
        return Err(unavailable());
    }
    let (root, directory) = inspect(&grant.root)?;
    if grant.root != root || directory.identity().map_err(|_| unavailable())? != grant.identity {
        return Err(unavailable());
    }
    Ok((root, directory))
}
