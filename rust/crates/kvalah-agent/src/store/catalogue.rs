use super::*;
use kvalah_core::Sha256Digest;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{fs::File, io::Read, time::UNIX_EPOCH};

pub const READ_LIMIT: u64 = 16 << 20;
pub const ACTIVE_LIMIT: u64 = 8 << 20;
const MAX_MEMBERS: usize = 20_000;
const METADATA_LIMIT: u64 = 16 << 10;
const VERSION: u8 = 1;

fn sha256(bytes: &[u8]) -> Sha256Digest {
    Sha256Digest::from_bytes(Sha256::digest(bytes).into())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChatMetadata {
    pub summary: Value,
    pub report_project: Option<String>,
    pub report_pending: bool,
    pub legacy_report: bool,
    pub unavailable: bool,
}

impl ChatMetadata {
    pub fn id(&self) -> &str {
        self.summary["id"].as_str().expect("validated catalogue id")
    }

    pub fn from_record(chat: &Value) -> Self {
        let managed = chat["workflow"]["managedFiles"].is_object();
        let pending = chat["workflow"]["terminalReportPending"] == true;
        let project = chat["project"]["path"].as_str();
        Self {
            summary: chat_summary(chat),
            unavailable: managed && project.is_some_and(|value| value.len() > 4096),
            report_project: project
                .filter(|path| managed && path.len() <= 4096)
                .map(str::to_owned),
            report_pending: pending,
            legacy_report: pending && chat["workflow"]["reportGeneration"].is_null(),
        }
    }

    pub fn unavailable(id: &str) -> Self {
        Self {
            summary: json!({"id":id,"title":id,"updated":0,"count":0,"historyUnavailable":true}),
            report_project: None,
            report_pending: false,
            legacy_report: false,
            unavailable: true,
        }
    }
}

fn short(value: &Value, limit: usize) -> Value {
    let Some(value) = value.as_str() else {
        return Value::Null;
    };
    let mut end = value.len().min(limit);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    json!(&value[..end])
}

pub fn chat_summary(chat: &Value) -> Value {
    let mut summary = json!({
        "id":chat["id"],"title":short(&chat["title"],512),"model":short(&chat["model"],512),
        "count":chat["messages"].as_array().map_or(0,Vec::len),
        "project":if chat["project"].is_object() {
            json!({"name":short(&chat["project"]["name"],512),"path":short(&chat["project"]["path"],4096)})
        } else {Value::Null},
    });
    for key in ["created", "updated", "deletedAt"] {
        if let Some(value) = chat[key].as_u64() {
            summary[key] = json!(value);
        }
    }
    if let Some(status) = chat["taskStatus"]
        .as_str()
        .filter(|value| value.len() <= 64)
    {
        summary["taskStatus"] = json!(status);
    }
    if chat["deletedAt"].is_u64() {
        summary["messages"] = summary["count"].clone();
    }
    summary
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FileStamp {
    bytes: u64,
    seconds: u64,
    nanos: u32,
}

impl FileStamp {
    fn read(file: &File) -> Result<Self> {
        let info = file.metadata()?;
        let time = info
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_err(Error::other)?;
        Ok(Self {
            bytes: info.len(),
            seconds: time.as_secs(),
            nanos: time.subsec_nanos(),
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Publication {
    version: u8,
    stamp: FileStamp,
    record_sha256: kvalah_core::Sha256Digest,
    metadata: ChatMetadata,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    publication: Publication,
    checksum: kvalah_core::Sha256Digest,
}

fn name(id: &str) -> Result<String> {
    if !valid_id(id) {
        return Err(invalid());
    }
    Ok(format!("{id}.json"))
}

fn meta_name(id: &str, archive: bool) -> Result<String> {
    Ok(format!(
        "{}-{}",
        if archive { "archive" } else { "live" },
        name(id)?
    ))
}

impl ChatStore {
    fn records(&self, archive: bool, create: bool) -> Result<Option<Directory>> {
        let directory = if archive { "trash" } else { "chats" };
        match self.profile.child(directory, create) {
            Ok(directory) => Ok(Some(directory)),
            Err(error) if error.code == kvalah_core::ErrorCode::NotFound => Ok(None),
            Err(error) => Err(Error::other(error)),
        }
    }

    pub fn record_ids(&self, archive: bool) -> Result<Vec<String>> {
        let (ids, overflow) = self.record_index(archive)?;
        if overflow {
            return Err(Error::new(
                ErrorKind::StorageFull,
                "history has unindexed records",
            ));
        }
        Ok(ids)
    }

    pub fn record_index(&self, archive: bool) -> Result<(Vec<String>, bool)> {
        let Some(dir) = self.records(archive, false)? else {
            return Ok((Vec::new(), false));
        };
        let (files, overflow) = record_names(&dir, MAX_MEMBERS)?;
        let ids = files
            .into_iter()
            .map(|mut file| {
                file.truncate(file.len() - ".json".len());
                file
            })
            .collect();
        Ok((ids, overflow))
    }

    pub(super) fn open_record(&self, id: &str, archive: bool) -> Result<File> {
        let missing = || Error::new(ErrorKind::NotFound, "chat record not found");
        self.records(archive, false)?
            .ok_or_else(missing)?
            .open_file(&name(id)?)
            .map_err(|error| {
                if error.code == kvalah_core::ErrorCode::NotFound {
                    missing()
                } else {
                    Error::other(error)
                }
            })
    }

    fn read_record(&self, id: &str, file: File, limit: u64) -> Result<(Value, Vec<u8>)> {
        let bytes = file.metadata()?.len();
        if bytes > limit {
            return Err(Error::new(
                ErrorKind::FileTooLarge,
                "chat exceeds the bounded history operation",
            ));
        }
        let mut buffer = Vec::with_capacity(bytes as usize);
        file.take(limit + 1).read_to_end(&mut buffer)?;
        self.body_reads.fetch_add(1, Ordering::Relaxed);
        self.body_bytes
            .fetch_add(buffer.len() as u64, Ordering::Relaxed);
        self.largest_body
            .fetch_max(buffer.len() as u64, Ordering::Relaxed);
        if buffer.len() as u64 > limit {
            return Err(Error::new(
                ErrorKind::FileTooLarge,
                "chat changed beyond the history limit",
            ));
        }
        let record: Value = serde_json::from_slice(&buffer)?;
        if record["id"] != id || !record["messages"].is_array() {
            return Err(invalid());
        }
        Ok((record, buffer))
    }

    pub fn load(&self, id: &str, archive: bool, limit: u64) -> Result<Value> {
        self.read_record(id, self.open_record(id, archive)?, limit)
            .map(|(record, _)| record)
    }

    pub fn history_metrics(&self) -> Value {
        json!({"body_reads":self.body_reads.load(Ordering::Relaxed),
            "body_bytes_read":self.body_bytes.load(Ordering::Relaxed),
            "largest_body_bytes":self.largest_body.load(Ordering::Relaxed),
            "clean_cache_records":0,"clean_cache_bytes":0,
            "read_record_limit_bytes":READ_LIMIT,"active_input_limit_bytes":ACTIVE_LIMIT,
            "persistent_catalogue":self.catalogue.is_some()})
    }

    pub fn metadata(&self, id: &str, archive: bool) -> Result<ChatMetadata> {
        let _guard = self
            .publication
            .lock()
            .map_err(|_| Error::other("catalogue publication lock poisoned"))?;
        let file = self.open_record(id, archive)?;
        let stamp = FileStamp::read(&file)?;
        if let Some(dir) = &self.catalogue
            && let Ok(Some(raw)) = dir.read(&meta_name(id, archive)?, METADATA_LIMIT)
            && let Ok(entry) = serde_json::from_slice::<Envelope>(&raw)
            && entry.publication.version == VERSION
            && entry.publication.stamp == stamp
            && entry.publication.metadata.summary["id"] == id
            && sha256(&serde_json::to_vec(&entry.publication)?) == entry.checksum
        {
            return Ok(entry.publication.metadata);
        }
        let (record, bytes) = match self.read_record(id, file, READ_LIMIT) {
            Ok(value) => value,
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::FileTooLarge | ErrorKind::InvalidData
                ) =>
            {
                return Ok(ChatMetadata::unavailable(id));
            }
            Err(error) => return Err(error),
        };
        let entry = Publication {
            version: VERSION,
            stamp,
            record_sha256: sha256(&bytes),
            metadata: ChatMetadata::from_record(&record),
        };
        // The record is authoritative. A failed derived write is repaired on
        // the next scan, and the checked summary is still usable.
        let _ = self.write_metadata(id, archive, &entry);
        Ok(entry.metadata)
    }

    fn write_metadata(&self, id: &str, archive: bool, entry: &Publication) -> Result<()> {
        if let Some(dir) = &self.catalogue {
            let encoded = serde_json::to_vec(&json!({
                "checksum":sha256(&serde_json::to_vec(entry)?),"publication":entry,
            }))?;
            if encoded.len() as u64 <= METADATA_LIMIT {
                dir.replace(&meta_name(id, archive)?, &encoded)
                    .map_err(Error::other)?;
            }
        }
        Ok(())
    }

    fn invalidate(&self, id: &str, archive: bool) -> Result<()> {
        if let Some(dir) = &self.catalogue {
            dir.remove(&meta_name(id, archive)?).map_err(Error::other)?;
        }
        Ok(())
    }

    pub(super) fn publish(&self, record: &Value, archive: bool, create: bool) -> Result<()> {
        let id = record["id"]
            .as_str()
            .filter(|id| valid_id(id))
            .ok_or_else(invalid)?;
        let dir = self.records(archive, true)?.ok_or_else(invalid)?;
        let file = name(id)?;
        let bytes = serialize_record(record)?;
        let _guard = self
            .publication
            .lock()
            .map_err(|_| Error::other("catalogue publication lock poisoned"))?;
        // Invalidate durably before changing the record. A crash at either
        // boundary leaves a cache miss, never a stale committed catalogue row.
        let new_record = match dir.open_file(&file) {
            Ok(_) => false,
            Err(error) if error.code == kvalah_core::ErrorCode::NotFound => true,
            Err(error) => return Err(Error::other(error)),
        };
        let mut sizes = self
            .sizes
            .lock()
            .map_err(|_| Error::other("history capacity lock"))?;
        let size = &mut sizes[usize::from(archive)];
        if new_record {
            admit_count(&dir, size, MAX_MEMBERS)?;
        }
        self.invalidate(id, archive)?;
        if create {
            dir.create(&file, &bytes)
        } else {
            dir.replace(&file, &bytes)
        }
        .map_err(Error::other)?;
        if new_record {
            *size = size.map(|size| size + 1);
        }
        if let Ok(stamp) = self
            .open_record(id, archive)
            .and_then(|file| FileStamp::read(&file))
        {
            let entry = Publication {
                version: VERSION,
                stamp,
                record_sha256: sha256(&bytes),
                metadata: ChatMetadata::from_record(record),
            };
            let _ = self.write_metadata(id, archive, &entry);
        }
        Ok(())
    }

    pub fn save_archive(&self, record: &Value) -> Result<()> {
        self.publish(record, true, false)
    }

    pub fn create_archive(&self, record: &Value) -> Result<()> {
        self.publish(record, true, true)
    }

    /// The migration already matched the exact record against its immutable
    /// plan under the publication lock. Rebuild its derived row from that
    /// record when resuming a partly completed import.
    pub fn index_verified(&self, record: &Value, archive: bool) -> Result<()> {
        let id = record["id"]
            .as_str()
            .filter(|id| valid_id(id))
            .ok_or_else(invalid)?;
        let _guard = self
            .publication
            .lock()
            .map_err(|_| Error::other("catalogue publication lock poisoned"))?;
        let stamp = FileStamp::read(&self.open_record(id, archive)?)?;
        let bytes = serde_json::to_vec(record)?;
        self.write_metadata(
            id,
            archive,
            &Publication {
                version: VERSION,
                stamp,
                record_sha256: sha256(&bytes),
                metadata: ChatMetadata::from_record(record),
            },
        )
    }

    pub fn remove_record(&self, id: &str, archive: bool) -> Result<()> {
        let _guard = self
            .publication
            .lock()
            .map_err(|_| Error::other("catalogue publication lock poisoned"))?;
        self.sizes
            .lock()
            .map_err(|_| Error::other("history capacity lock"))?[usize::from(archive)] = None;
        self.invalidate(id, archive)?;
        if let Some(dir) = self.records(archive, false)? {
            dir.remove(&name(id)?).map_err(Error::other)?;
        }
        Ok(())
    }
}

fn serialize_record(record: &Value) -> Result<Vec<u8>> {
    struct Bounded(Vec<u8>);
    impl std::io::Write for Bounded {
        fn write(&mut self, data: &[u8]) -> Result<usize> {
            if self.0.len().saturating_add(data.len()) > READ_LIMIT as usize {
                return Err(Error::new(
                    ErrorKind::FileTooLarge,
                    "chat exceeds the readable envelope",
                ));
            }
            self.0.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }
    let mut buffer = Bounded(Vec::new());
    serde_json::to_writer(&mut buffer, record).map_err(|error| {
        Error::new(
            error.io_error_kind().unwrap_or(ErrorKind::InvalidData),
            error,
        )
    })?;
    Ok(buffer.0)
}

fn record_names(dir: &Directory, limit: usize) -> Result<(Vec<String>, bool)> {
    dir.file_names(limit, |file| {
        file.strip_suffix(".json").is_some_and(valid_id)
    })
    .map_err(Error::other)
}

fn admit_count(dir: &Directory, size: &mut Option<usize>, max: usize) -> Result<()> {
    if size.is_none() {
        let (found, overflow) = record_names(dir, max)?;
        if overflow {
            return Err(Error::new(
                ErrorKind::StorageFull,
                "history record count exceeds the limit",
            ));
        }
        *size = Some(found.len());
    }
    if size.is_some_and(|size| size >= max) {
        return Err(Error::new(
            ErrorKind::StorageFull,
            "history record count reached the limit",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, title: &str, payload: &str) -> Value {
        json!({"id":id,"title":title,"updated":8,"messages":[{"role":"assistant","content":payload}]})
    }

    #[test]
    fn catalogue_reads_bodies_only_to_repair_missing_corrupt_or_stale_rows() {
        let directory = tempfile::tempdir().unwrap();
        let payload = "история".repeat(75_000);
        {
            let store = ChatStore::open(directory.path()).unwrap();
            for index in 0..8 {
                store
                    .create_record(&record(&format!("chat-{index}"), "catalogued", &payload))
                    .unwrap();
            }
        }
        let store = ChatStore::open(directory.path()).unwrap();
        let keys = store.record_ids(false).unwrap();
        for id in &keys {
            let row = store.metadata(id, false).unwrap();
            assert_eq!(row.summary["title"], "catalogued");
            assert!(row.summary.get("messages").is_none());
        }
        assert_eq!(store.history_metrics()["body_reads"], 0);
        let catalogue = store.catalogue.as_ref().unwrap();
        catalogue.replace("live-chat-1.json", b"{").unwrap();
        catalogue.remove("live-chat-2.json").unwrap();
        store
            .chats
            .replace(
                "chat-3.json",
                &serde_json::to_vec(&record("chat-3", "changed", "stale index")).unwrap(),
            )
            .unwrap();
        assert_eq!(
            store.metadata("chat-3", false).unwrap().summary["title"],
            "changed"
        );
        for id in &keys {
            store.metadata(id, false).unwrap();
        }
        assert_eq!(store.history_metrics()["body_reads"], 3);
        assert_eq!(
            store.load("chat-0", false, READ_LIMIT).unwrap()["messages"][0]["content"],
            payload
        );
        assert_eq!(store.history_metrics()["clean_cache_records"], 0);
    }

    #[test]
    fn record_publication_is_authoritative_when_catalogue_update_is_interrupted() {
        let directory = tempfile::tempdir().unwrap();
        let store = ChatStore::open(directory.path()).unwrap();
        store
            .create_record(&record("one", "original", "partial"))
            .unwrap();
        store.invalidate("one", false).unwrap();
        store
            .chats
            .replace(
                "one.json",
                &serde_json::to_vec(&record("one", "durable", "new partial")).unwrap(),
            )
            .unwrap();
        drop(store);
        let store = ChatStore::open(directory.path()).unwrap();
        assert_eq!(
            store.metadata("one", false).unwrap().summary["title"],
            "durable"
        );
        assert_eq!(
            store.load("one", false, READ_LIMIT).unwrap()["messages"][0]["content"],
            "new partial"
        );
        assert!(
            store
                .create_record(&record("one", "unpublished", "other"))
                .is_err()
        );
        assert_eq!(
            store.metadata("one", false).unwrap().summary["title"],
            "durable"
        );
        assert_eq!(store.history_metrics()["clean_cache_bytes"], 0);
    }

    #[test]
    fn a_chat_larger_than_active_admission_stays_readable_within_view_budget() {
        let directory = tempfile::tempdir().unwrap();
        let store = ChatStore::open(directory.path()).unwrap();
        let value = record("large", "large", &"x".repeat(ACTIVE_LIMIT as usize));
        store.save(&value).unwrap();
        assert_eq!(
            store.metadata("large", false).unwrap().summary["title"],
            "large"
        );
        assert_eq!(
            store.load("large", false, ACTIVE_LIMIT).unwrap_err().kind(),
            ErrorKind::FileTooLarge
        );
        assert_eq!(store.load("large", false, READ_LIMIT).unwrap(), value);
    }
}
#[test]
fn capacity_ignores_non_records_and_never_admits_an_extra_record() {
    let fixture = tempfile::tempdir().unwrap();
    let dir = Directory::open(fixture.path()).unwrap();
    dir.create("creating-scratch", b"temporary").unwrap();
    dir.create_directory("outside.json").unwrap();
    dir.create("first.json", b"{}").unwrap();
    let mut size = None;
    admit_count(&dir, &mut size, 2).unwrap();
    assert_eq!(size, Some(1));
    dir.create("second.json", b"{}").unwrap();
    size = None;
    assert_eq!(
        admit_count(&dir, &mut size, 2).unwrap_err().kind(),
        ErrorKind::StorageFull
    );
    dir.create("legacy-third.json", b"{}").unwrap();
    let (retained, overflow) = record_names(&dir, 2).unwrap();
    assert_eq!(retained.len(), 2);
    assert!(overflow);
}
