use base64::{Engine, engine::general_purpose::STANDARD};
use kvalah_storage::Directory;
use serde_json::Value;
use std::io::{Error, ErrorKind, Result};
use std::path::Path;
use std::sync::{
    Mutex,
    atomic::{AtomicU64, Ordering},
};

mod catalogue;
mod legacy;
pub use catalogue::{ACTIVE_LIMIT, ChatMetadata, READ_LIMIT, chat_summary};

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
    catalogue: Option<Directory>,
    publication: Mutex<()>,
    sizes: Mutex<[Option<usize>; 2]>,
    body_reads: AtomicU64,
    body_bytes: AtomicU64,
    largest_body: AtomicU64,
}

impl ChatStore {
    pub fn open(path: &Path) -> Result<Self> {
        let profile = Directory::open(path).map_err(Error::other)?;
        let store = Self::open_records(profile)?;
        store.migrate_legacy(|| false)?;
        Ok(store)
    }

    /// Open the current per-chat format without invoking legacy source migration.
    pub fn open_records(profile: Directory) -> Result<Self> {
        let chats = profile.child("chats", true).map_err(Error::other)?;
        let catalogue = profile.child("history-catalog-v1", true).ok();
        Ok(Self {
            profile,
            chats,
            catalogue,
            publication: Mutex::new(()),
            sizes: Mutex::new([None, None]),
            body_reads: AtomicU64::new(0),
            body_bytes: AtomicU64::new(0),
            largest_body: AtomicU64::new(0),
        })
    }

    pub fn create_record(&self, record: &Value) -> Result<()> {
        self.publish(record, false, true)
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
        self.publish(record, false, false)
    }

    pub fn archived_report_projects(&self) -> Result<Vec<String>> {
        let mut projects = Vec::new();
        for id in self.record_ids(true)? {
            let meta = self.metadata(&id, true)?;
            if meta.unavailable {
                return Err(invalid());
            }
            if let Some(project) = meta.report_project {
                projects.push(project);
            }
        }
        Ok(projects)
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        if !valid_id(id) {
            return Err(invalid());
        }
        self.remove_record(id, false)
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
