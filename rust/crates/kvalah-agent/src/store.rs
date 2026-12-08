use base64::{Engine, engine::general_purpose::STANDARD};
use kvalah_storage::Directory;
use serde_json::Value;
use std::io::{Error, ErrorKind, Result};
use std::path::Path;

const MAX_CHAT_BYTES: u64 = 128 << 20;
fn invalid() -> Error {
    Error::new(ErrorKind::InvalidData, "invalid chat record")
}

pub fn valid_id(id: &str) -> bool {
    (1..=80).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub struct ChatStore {
    profile: Directory,
    chats: Directory,
}

impl ChatStore {
    pub fn open(path: &Path) -> Result<Self> {
        let profile = Directory::open(path).map_err(Error::other)?;
        let store = Self::open_records(profile)?;
        if let Some(bytes) = store
            .profile
            .read("chats.json", MAX_CHAT_BYTES)
            .map_err(Error::other)?
        {
            let legacy: Vec<Value> = serde_json::from_slice(&bytes).map_err(Error::other)?;
            for chat in legacy {
                if let Some(id) = chat["id"].as_str().filter(|id| valid_id(id))
                    && store
                        .chats
                        .read(&format!("{id}.json"), MAX_CHAT_BYTES)
                        .map_err(Error::other)?
                        .is_none()
                {
                    store.save(&chat)?;
                }
            }
            if store
                .profile
                .read("chats.json.migrated", MAX_CHAT_BYTES)
                .map_err(Error::other)?
                .is_none()
            {
                store
                    .profile
                    .rename("chats.json", "chats.json.migrated")
                    .map_err(Error::other)?;
            }
        }
        Ok(store)
    }

    /// Open the current per-chat format without invoking legacy source migration.
    pub fn open_records(profile: Directory) -> Result<Self> {
        let chats = profile.child("chats", true).map_err(Error::other)?;
        Ok(Self { profile, chats })
    }

    pub fn create_record(&self, record: &Value) -> Result<()> {
        let id = record["id"]
            .as_str()
            .filter(|id| valid_id(id))
            .ok_or_else(invalid)?;
        self.chats
            .create(&format!("{id}.json"), &serde_json::to_vec(record)?)
            .map_err(Error::other)
    }

    pub fn list(&self) -> Result<Vec<Value>> {
        let mut chats = Vec::new();
        for (name, kind) in self.chats.entries().map_err(Error::other)? {
            let Some(id) = name.strip_suffix(".json").filter(|id| valid_id(id)) else {
                continue;
            };
            if kind == "file"
                && let Ok(Some(bytes)) = self.chats.read(&name, MAX_CHAT_BYTES)
                && let Ok(chat) = serde_json::from_slice::<Value>(&bytes)
                && chat["id"].as_str() == Some(id)
            {
                chats.push(chat);
            }
        }
        chats.sort_by_key(|chat| std::cmp::Reverse(chat["updated"].as_u64().unwrap_or(0)));
        Ok(chats)
    }

    pub fn save(&self, record: &Value) -> Result<()> {
        let id = record["id"]
            .as_str()
            .filter(|id| valid_id(id))
            .ok_or_else(invalid)?;
        self.chats
            .replace(&format!("{id}.json"), &serde_json::to_vec(record)?)
            .map_err(Error::other)
    }

    pub fn archived_report_projects(&self) -> Result<Vec<String>> {
        let trash = match self.profile.child("trash", false) {
            Ok(dir) => dir,
            Err(error) if error.code == kvalah_core::ErrorCode::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(Error::other(error)),
        };
        let mut projects = Vec::new();
        for (name, kind) in trash.entries().map_err(Error::other)? {
            let Some(id) = name.strip_suffix(".json").filter(|id| valid_id(id)) else {
                continue;
            };
            if kind == "file"
                && let Some(bytes) = trash.read(&name, MAX_CHAT_BYTES).map_err(Error::other)?
            {
                let chat: Value = serde_json::from_slice(&bytes)?;
                if chat["id"] == id
                    && chat["workflow"]["managedFiles"].is_object()
                    && let Some(project) = chat["project"]["path"].as_str()
                {
                    projects.push(project.into());
                }
            }
        }
        Ok(projects)
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        if !valid_id(id) {
            return Err(invalid());
        }
        self.chats
            .remove(&format!("{id}.json"))
            .map_err(Error::other)
    }

    pub fn save_settings(&self, settings: &Value) -> Result<()> {
        self.profile
            .replace("settings.json", &serde_json::to_vec(settings)?)
            .map_err(Error::other)
    }

    pub fn attachment(&self, id: &str, preview: bool, contents: Option<String>) -> Result<Value> {
        if !valid_id(id) {
            return Err(invalid());
        }
        let dir = self
            .profile
            .child("uploads", contents.is_some())
            .map_err(Error::other)?;
        let name = if preview {
            format!("{id}.txt")
        } else {
            id.to_owned()
        };
        match contents {
            Some(encoded) => {
                let bytes = STANDARD.decode(encoded).map_err(Error::other)?;
                if bytes.len() > 20 << 20 {
                    return Err(invalid());
                }
                dir.create(&name, &bytes).map_err(Error::other)?;
                Ok(Value::Null)
            }
            None => {
                let bytes = dir
                    .read(&name, 20 << 20)
                    .map_err(Error::other)?
                    .ok_or_else(|| Error::new(ErrorKind::NotFound, "attachment"))?;
                Ok(Value::String(STANDARD.encode(bytes)))
            }
        }
    }
}
