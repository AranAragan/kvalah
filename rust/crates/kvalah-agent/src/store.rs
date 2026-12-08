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
    body_reads: AtomicU64,
    body_bytes: AtomicU64,
    largest_body: AtomicU64,
}

impl ChatStore {
    pub fn open(path: &Path) -> Result<Self> {
        let profile = Directory::open(path).map_err(Error::other)?;
        let store = Self::open_records(profile)?;
        store.migrate_legacy()?;
        Ok(store)
    }

    pub fn migrate_legacy(&self) -> Result<()> {
        use serde::de::{SeqAccess, Visitor};
        use std::{cell::Cell, io::Read};
        struct RecordReader<'a, R> {
            reader: R,
            remaining: &'a Cell<u64>,
        }
        impl<R: Read> Read for RecordReader<'_, R> {
            fn read(&mut self, bytes: &mut [u8]) -> Result<usize> {
                let cap = bytes.len().min(self.remaining.get() as usize);
                if cap == 0 && !bytes.is_empty() {
                    return Err(Error::new(
                        ErrorKind::FileTooLarge,
                        "legacy chat exceeds the body budget; source retained",
                    ));
                }
                let read = self.reader.read(&mut bytes[..cap])?;
                self.remaining.set(self.remaining.get() - read as u64);
                Ok(read)
            }
        }
        struct Legacy<'a> {
            store: &'a ChatStore,
            remaining: &'a Cell<u64>,
        }
        impl<'de> Visitor<'de> for Legacy<'_> {
            type Value = ();
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a legacy chat array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
                loop {
                    self.remaining.set(READ_LIMIT + 1);
                    let Some(chat) = seq.next_element::<Value>()? else {
                        return Ok(());
                    };
                    if let Some(id) = chat["id"].as_str().filter(|id| valid_id(id)) {
                        match self.store.chats.open_file(&format!("{id}.json")) {
                            Ok(_) => continue,
                            Err(error) if error.code == kvalah_core::ErrorCode::NotFound => (),
                            Err(error) => return Err(serde::de::Error::custom(error)),
                        }
                        self.store
                            .create_record(&chat)
                            .map_err(serde::de::Error::custom)?;
                    }
                }
            }
        }
        let file = match self.profile.open_file("chats.json") {
            Ok(file) => file,
            Err(error) if error.code == kvalah_core::ErrorCode::NotFound => return Ok(()),
            Err(error) => return Err(Error::other(error)),
        };
        // Legacy bundles are read only on the background migration path.
        // Existing limits on legacy bundles still apply.
        if file.metadata()?.len() > MAX_CHAT_BYTES {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "legacy chat archive exceeds its import limit",
            ));
        }
        use serde::de::Deserializer;
        let remaining = Cell::new(READ_LIMIT + 1);
        let mut input = serde_json::Deserializer::from_reader(RecordReader {
            reader: std::io::BufReader::new(file),
            remaining: &remaining,
        });
        input.deserialize_seq(Legacy {
            store: self,
            remaining: &remaining,
        })?;
        input.end()?;
        drop(input);
        match self.profile.open_file("chats.json.migrated") {
            Ok(_) => (),
            Err(error) if error.code == kvalah_core::ErrorCode::NotFound => {
                self.profile
                    .rename("chats.json", "chats.json.migrated")
                    .map_err(Error::other)?;
            }
            Err(error) => return Err(Error::other(error)),
        }
        Ok(())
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
