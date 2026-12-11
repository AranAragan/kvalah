//! Read-only, bounded inventory of the Node profile formats.
use super::{Error, Limits, Object, Plan, Result, Snapshot, fail, file_digest, json_bytes, read};
use kvalah_agent::store::valid_id;
use kvalah_core::{ErrorCode, Sha256Digest};
use kvalah_storage::Directory;
use serde::{
    Deserialize,
    de::{self, SeqAccess, Visitor},
};
use serde_json::{Map, Value, json};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    fmt,
    io::{self, BufReader, Read},
    path::Path,
};

const UI_LANGUAGES: &[&str] = &[
    "ru", "en", "uk", "de", "fr", "es", "pt-BR", "zh-CN", "tr", "ja",
];
const ATTACHMENT_MAX: u64 = 20 << 20;
const SETTINGS_MAX: u64 = 4 << 20;

pub(super) struct Source {
    pub data: Directory,
    pub shell: Directory,
}

pub(super) fn optional_dir(parent: &Directory, name: &str) -> Result<Option<Directory>> {
    match parent.child(name, false) {
        Ok(dir) => Ok(Some(dir)),
        Err(error) if error.code == ErrorCode::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn has_profile_files(dir: &Directory) -> Result<bool> {
    Ok(dir
        .entries_bounded(super::MAX_OBJECTS)?
        .iter()
        .any(|(name, _)| {
            matches!(
                name.as_str(),
                "chats" | "trash" | "chats.json" | "settings.json"
            )
        }))
}

impl Source {
    pub fn open(path: &Path) -> Result<Self> {
        let shell = Directory::open(path)?;
        let root_layout = has_profile_files(&shell)?;
        let data = match optional_dir(&shell, "data")? {
            Some(data) if has_profile_files(&data)? => {
                if root_layout {
                    return Err(fail(
                        "AMBIGUOUS_SOURCE",
                        "two Node profile layouts were found",
                    ));
                }
                data
            }
            _ if root_layout => Directory::open(path)?,
            _ => {
                return Err(fail(
                    "UNKNOWN_SCHEMA",
                    "no supported Node profile was found",
                ));
            }
        };
        let source = Self { data, shell };
        source.check_quiescence()?;
        Ok(source)
    }

    pub fn check_quiescence(&self) -> Result<()> {
        check_quiescence(&[&self.shell, &self.data])
    }
}

pub(super) fn check_quiescence(directories: &[&Directory]) -> Result<()> {
    for directory in directories {
            for (name, _) in directory.entries_bounded(super::MAX_OBJECTS)? {
                if name.starts_with(".kvalah-node-") && name.ends_with(".writer") {
                    check_node_writer(directory, &name)?;
                }
            }
            match directory.open_file(".kvalah-desktop-writer") {
                Ok(file) => file.try_lock().map_err(|_| {
                    fail(
                        "SOURCE_REQUIRES_QUIESCENCE",
                        "source has an active Desktop writer",
                    )
                })?,
                Err(error) if error.code == ErrorCode::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeWriter {
    format: String,
    pid: u32,
    nonce: String,
    platform: String,
    generation: String,
}

fn check_node_writer(directory: &Directory, name: &str) -> Result<()> {
    let unknown = || {
        fail(
            "SOURCE_REQUIRES_QUIESCENCE",
            "Node writer identity cannot be verified",
        )
    };
    let (pid, nonce) = name
        .strip_prefix(".kvalah-node-")
        .and_then(|name| name.strip_suffix(".writer"))
        .and_then(|name| name.split_once('-'))
        .and_then(|(pid, nonce)| Some((pid.parse::<u32>().ok()?, nonce)))
        .filter(|(pid, nonce)| {
            *pid > 0 && nonce.len() == 16 && nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .ok_or_else(unknown)?;
    let Some(bytes) = directory.read(name, 2048).map_err(|_| unknown())? else {
        return Ok(());
    };
    if bytes == b"kvalah-node-writer/1\n" {
        // A legacy marker supplies no generation. Only a definitive process
        // exit is allowed, and a live PID reused by any process stays busy.
    } else {
        let proof: NodeWriter = serde_json::from_slice(&bytes).map_err(|_| unknown())?;
        if proof.format != "kvalah-node-writer/2"
            || proof.pid != pid
            || proof.nonce != nonce
            || proof.platform != "win32"
            || !cfg!(windows)
        {
            return Err(unknown());
        }
        let generation = proof
            .generation
            .parse::<u64>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(unknown)?;
        #[cfg(windows)]
        if let Ok(actual) = kvalah_platform::windows_process_generation(pid)
            && actual != generation
        {
            return Err(fail(
                "SOURCE_REQUIRES_QUIESCENCE",
                "Node writer PID belongs to another process generation",
            ));
        }
        #[cfg(not(windows))]
        let _ = generation;
    }
    if !matches!(kvalah_platform::process_has_exited(pid), Ok(true)) {
        return Err(fail(
            "SOURCE_REQUIRES_QUIESCENCE",
            "Node writer is active or its exit cannot be confirmed",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum ChatFormat {
    PerChat,
    Array,
}

impl ChatFormat {
    pub fn name(self) -> &'static str {
        match self {
            Self::PerChat => "node-per-chat/1",
            Self::Array => "node-array/1",
        }
    }
}

pub(super) fn inspect(
    source: &Source,
    src: &Path,
    dest: &Path,
    limits: Limits,
) -> Result<Snapshot> {
    source.check_quiescence()?;
    let names = source.data.entries_bounded(super::MAX_OBJECTS)?;
    let has = |key: &str| names.iter().any(|(name, _)| name == key);
    let format = match (has("chats"), has("chats.json")) {
        (true, true) => {
            return Err(fail(
                "AMBIGUOUS_SOURCE",
                "active per-chat records and an active legacy array coexist",
            ));
        }
        (false, true) => ChatFormat::Array,
        (true, false) => ChatFormat::PerChat,
        _ if has("chats.json.migrated") => {
            return Err(fail(
                "UNKNOWN_SCHEMA",
                "only a retired history backup is available",
            ));
        }
        _ => ChatFormat::PerChat,
    };
    let mut plan = Plan::new(src, dest, format.name(), limits);
    let mut attachment_ids = BTreeMap::new();
    let mut logical_ids = BTreeSet::new();
    if matches!(format, ChatFormat::Array) {
        let (digest, _) = file_digest(
            source.data.open_file("chats.json")?,
            limits.total,
            &mut || Ok(()),
        )?;
        plan.array_sha256 = Some(digest);
    }
    walk_chats(source, format, limits, |chat, archived, source_sha| {
        let id = chat["id"].as_str().expect("validated chat").to_owned();
        if !logical_ids.insert(id.to_ascii_lowercase()) {
            return Err(fail(
                "CHAT_ID_CONFLICT",
                "the same chat ID appears more than once",
            ));
        }
        attachments(&chat, &mut attachment_ids)?;
        let bytes = json_bytes(&chat)?;
        if bytes.len() as u64 > limits.record {
            return Err(fail(
                "RECORD_BUDGET",
                "one migrated chat exceeds the record budget",
            ));
        }
        if archived {
            plan.archived += 1;
        } else {
            plan.chats += 1;
        }
        plan.insert(Object::content(
            if archived { "trash" } else { "chats" },
            &format!("{id}.json"),
            &id,
            source_sha,
            &bytes,
        ))
    })?;
    let uploads = optional_dir(&source.data, "uploads")?;
    for (id, expected_bytes) in attachment_ids {
        let dir = uploads.as_ref().ok_or_else(|| {
            fail(
                "ATTACHMENT_MISSING",
                "referenced uploads directory is missing",
            )
        })?;
        for name in [id.clone(), format!("{id}.txt")] {
            let file = match dir.open_file(&name) {
                Ok(file) => file,
                Err(error) if error.code == ErrorCode::NotFound && name != id => continue,
                Err(error) if error.code == ErrorCode::NotFound => {
                    return Err(fail(
                        "ATTACHMENT_MISSING",
                        "a referenced attachment file is missing",
                    ));
                }
                Err(error) => return Err(error.into()),
            };
            let (digest, bytes) = file_digest(file, ATTACHMENT_MAX, &mut || Ok(()))?;
            if name == id {
                if expected_bytes.is_some_and(|value| value != bytes) {
                    return Err(fail(
                        "ATTACHMENT_CHANGED",
                        "attachment size differs from the chat reference",
                    ));
                }
                plan.attachments += 1;
            }
            plan.insert(Object::blob(&name, &id, digest, bytes))?;
        }
    }
    if let Some(dir) = uploads.as_ref() {
        let names = dir.entries_bounded(super::MAX_OBJECTS)?;
        plan.unreferenced_uploads = names
            .iter()
            .filter(|(name, _)| !plan.objects.contains_key(&format!("uploads/{name}")))
            .count();
    }
    let settings_raw = read(&source.data, "settings.json", SETTINGS_MAX)?;
    let language_raw = read(&source.shell, "language.json", 8192)?;
    let (settings, language) =
        preferences(settings_raw.as_deref(), language_raw.as_deref(), &mut plan)?;
    for (category, present, reason) in [
        (
            "Compute",
            names
                .iter()
                .any(|(name, _)| name.starts_with("compute") || name == "rust-storage"),
            "Compute assignments, database/WAL, leases and receipts need a separate cutover",
        ),
        (
            "Registration and OS secrets",
            names
                .iter()
                .any(|(name, _)| name == "credentials" || name.contains("identity")),
            "device identity, permissions and credentials remain with the original profile",
        ),
        (
            "Models and projects",
            plan.chats + plan.archived > 0,
            "only data references are retained",
        ),
        (
            "Browser-only preferences",
            source
                .shell
                .entries_bounded(super::MAX_OBJECTS)?
                .iter()
                .any(|(name, _)| matches!(name.as_str(), "Local Storage" | "Preferences")),
            "Chromium state is outside the portable settings format",
        ),
    ] {
        if present {
            plan.compatibility
                .insert(category.to_owned(), reason.to_owned());
        }
    }
    plan.insert(Object::content(
        "profile",
        "settings.json",
        "settings",
        digest_optional(settings_raw.as_deref()),
        &settings,
    ))?;
    if let Some(bytes) = &language {
        plan.insert(Object::content(
            "shell",
            "language.json",
            "interface-language",
            digest_optional(language_raw.as_deref()),
            bytes,
        ))?;
    }
    source.check_quiescence()?;
    Ok(Snapshot {
        plan,
        format,
        settings,
        language,
    })
}

fn digest_optional(bytes: Option<&[u8]>) -> Sha256Digest {
    super::digest(bytes.unwrap_or_default())
}

fn preferences(
    settings: Option<&[u8]>,
    language: Option<&[u8]>,
    plan: &mut Plan,
) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
    let value = match settings {
        Some(bytes) => super::parse::<Map<String, Value>>(bytes, "invalid Node settings")?,
        None => Map::new(),
    };
    let mut portable = Map::new();
    let mut unknown = 0;
    for (key, val) in &value {
        let in_enum = |options: &[&str]| val.as_str().is_some_and(|text| options.contains(&text));
        let in_number = |min: f64, max: f64| val.as_f64().is_some_and(|n| (min..=max).contains(&n));
        let supported = match key.as_str() {
            "model" => val.as_str().is_some_and(|s| {
                !s.trim().is_empty() && s.len() < 512 && !s.chars().any(char::is_control)
            }),
            "context" => val
                .as_u64()
                .is_some_and(|n| [4096, 8192, 16384, 32768, 65536, 131072].contains(&n)),
            "maxSteps" => val.as_u64().is_some_and(|n| (1..=60).contains(&n)),
            "thinking" | "agent" => val.is_boolean(),
            "provider" => in_enum(&["ollama", "openai"]),
            "toolMode" => in_enum(&["auto", "native", "text"]),
            "replyLanguage" => in_enum(&["ui", "auto"]),
            "language" => in_enum(UI_LANGUAGES),
            "languageSource" => in_enum(&["auto", "user"]),
            "temperature" => in_number(0.0, 2.0),
            "modelResponseTimeoutMinutes" => val.as_u64().is_some_and(|n| {
                (1..=u64::from(kvalah_inference::MAX_RESPONSE_MINUTES)).contains(&n)
            }),
            "ollamaUrl" | "baseUrl" => val
                .as_str()
                .and_then(|s| url::Url::parse(s).ok())
                .is_some_and(|u| {
                    matches!(u.scheme(), "http" | "https")
                        && u.has_host()
                        && u.username().is_empty()
                        && u.password().is_none()
                        && u.query().is_none()
                        && u.fragment().is_none()
                }),
            "apiKey" => {
                if val.as_str().is_some_and(|s| !s.is_empty()) {
                    plan.compatibility.insert(
                        "Provider credential".to_owned(),
                        "configuration required in Native Preview".to_owned(),
                    );
                }
                continue;
            }
            "approvalMode" | "allowRules" | "workspace" | "poolPrevious" | "_runtimePeer" => {
                plan.compatibility.insert(
                    "Execution settings".to_owned(),
                    "Native uses its isolated workspace and normal approvals".to_owned(),
                );
                continue;
            }
            _ => {
                unknown += 1;
                continue;
            }
        };
        if !supported {
            plan.compatibility.insert(
                format!("Setting {key}"),
                "unsupported value; Native default applies".to_owned(),
            );
        } else {
            portable.insert(key.clone(), val.clone());
        }
    }
    if unknown != 0 {
        plan.compatibility.insert(
            "Other settings".to_owned(),
            format!("{unknown} fields remain in the source profile"),
        );
    }
    let shell = language
        .map(|bytes| super::parse::<Value>(bytes, "invalid interface language preference"))
        .transpose()?;
    let shell_language = shell
        .as_ref()
        .map(|pref| {
            pref["language"]
                .as_str()
                .filter(|s| UI_LANGUAGES.contains(s))
                .ok_or_else(|| {
                    fail(
                        "UNKNOWN_SCHEMA",
                        "unsupported interface language preference",
                    )
                })
        })
        .transpose()?;
    let server = portable.get("language").and_then(Value::as_str);
    let server_manual = portable.get("languageSource").is_some_and(|s| s == "user");
    let shell_manual = shell.as_ref().is_some_and(|pref| pref["source"] == "user");
    let chosen = server
        .filter(|_| server_manual)
        .map(|lang| (lang, "user"))
        .or_else(|| {
            shell_language
                .filter(|_| shell_manual)
                .map(|lang| (lang, "user"))
        })
        .or_else(|| server.or(shell_language).map(|lang| (lang, "auto")))
        .map(|(lang, origin)| (lang.to_owned(), origin));
    let local = chosen.map(|(lang, origin)| {
        portable.insert("language".to_owned(), json!(lang));
        portable.insert("languageSource".to_owned(), json!(origin));
        json!({"language":lang,"source":origin})
    });
    Ok((
        json_bytes(&portable)?,
        local.as_ref().map(json_bytes).transpose()?,
    ))
}

pub(super) fn walk_chats(
    source: &Source,
    format: ChatFormat,
    limits: Limits,
    mut visit: impl FnMut(Value, bool, Sha256Digest) -> Result<()>,
) -> Result<()> {
    let visit = &mut visit;
    match format {
        ChatFormat::PerChat => walk_directory(&source.data, "chats", false, limits.record, visit)?,
        ChatFormat::Array => {
            let file = source.data.open_file("chats.json")?;
            read_array(file, limits.record, |record| {
                let digest = super::digest(&json_bytes(&record)?);
                visit(check_chat(record, None, false)?, false, digest)
            })?;
        }
    }
    walk_directory(&source.data, "trash", true, limits.record, visit)
}

fn walk_directory(
    parent: &Directory,
    name: &str,
    archived: bool,
    limit: u64,
    visit: &mut impl FnMut(Value, bool, Sha256Digest) -> Result<()>,
) -> Result<()> {
    if let Some(dir) = optional_dir(parent, name)? {
        let mut members = dir.entries_bounded(super::MAX_OBJECTS)?;
        members.sort_unstable();
        for (name, kind) in members {
            let id = name.strip_suffix(".json").filter(|id| valid_id(id));
            if let (Some(id), "file") = (id, kind) {
                let bytes = read(&dir, &name, limit)?
                    .ok_or_else(|| fail("SOURCE_CHANGED", "chat disappeared during inspection"))?;
                let record = super::parse(&bytes, "invalid chat record")?;
                visit(
                    check_chat(record, Some(id), archived)?,
                    archived,
                    super::digest(&bytes),
                )?;
            } else {
                return Err(fail(
                    "INVALID_CHAT",
                    "chat storage has an unsupported member or a temporary writer file",
                ));
            }
        }
    }
    Ok(())
}

fn check_chat(mut chat: Value, filename: Option<&str>, archived: bool) -> Result<Value> {
    let id = chat["id"].as_str().filter(|id| valid_id(id));
    if id.is_none()
        || filename.is_some_and(|name| id != Some(name))
        || !chat["title"].is_string()
        || !chat["messages"].as_array().is_some_and(|messages| {
            messages
                .iter()
                .all(|message| message.is_object() && message["role"].is_string())
        })
        || (archived && !chat["deletedAt"].is_u64())
        || chat.get("m1Import").is_some()
    {
        return Err(fail(
            "INVALID_CHAT",
            "chat schema or identity differs from the Node format",
        ));
    }
    let record = chat.as_object_mut().expect("validated chat");
    let project = record.remove("project");
    let workflow = record.remove("workflow");
    if project.is_some() || workflow.is_some() {
        record.insert(
            "m1Import".into(),
            json!({"project":project,"workflow":workflow}),
        );
    }
    if record
        .get("taskStatus")
        .is_some_and(|value| value == "running")
    {
        record.insert("taskStatus".into(), json!("interrupted"));
    }
    Ok(chat)
}

fn attachments(chat: &Value, ids: &mut BTreeMap<String, Option<u64>>) -> Result<()> {
    let add = |list: &Value, ids: &mut BTreeMap<String, Option<u64>>| -> Result<()> {
        if list.is_null() {
            return Ok(());
        }
        let list = list
            .as_array()
            .ok_or_else(|| fail("INVALID_ATTACHMENT", "attachment list is invalid"))?;
        for entry in list {
            let id = entry
                .as_str()
                .or_else(|| entry["id"].as_str())
                .filter(|id| valid_id(id) && !id.bytes().any(|b| b.is_ascii_uppercase()))
                .ok_or_else(|| {
                    fail(
                        "INVALID_ATTACHMENT",
                        "attachment reference is outside uploads",
                    )
                })?;
            for key in ["path", "localPath", "file"] {
                if let Some(path) = entry.get(key) {
                    let expected = format!("uploads/{id}");
                    if path
                        .as_str()
                        .is_none_or(|path| path != id && path != expected)
                    {
                        return Err(fail(
                            "INVALID_ATTACHMENT",
                            "attachment path is outside uploads",
                        ));
                    }
                }
            }
            let size = match entry.get("size") {
                Some(size) => Some(
                    size.as_u64()
                        .ok_or_else(|| fail("INVALID_ATTACHMENT", "attachment size is invalid"))?,
                ),
                None => None,
            };
            let previous = ids.entry(id.to_owned()).or_default();
            if previous.is_some() && size.is_some() && *previous != size {
                return Err(fail(
                    "ATTACHMENT_CHANGED",
                    "conflicting attachment sizes for one ID",
                ));
            }
            *previous = size.or(*previous);
            if ids.len() > super::MAX_OBJECTS {
                return Err(fail("RECORD_BUDGET", "too many referenced attachments"));
            }
        }
        Ok(())
    };
    add(&chat["uploads"], ids)?;
    for message in chat["messages"].as_array().expect("validated chat") {
        add(&message["attachments"], ids)?;
    }
    Ok(())
}

struct Limited<'a, R> {
    reader: R,
    remaining: &'a Cell<u64>,
}

impl<R: Read> Read for Limited<'_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let allowed = bytes.len().min(self.remaining.get() as usize);
        if allowed == 0 && !bytes.is_empty() {
            return Err(io::Error::other(
                "legacy chat record exceeds its streaming limit",
            ));
        }
        let n = self.reader.read(&mut bytes[..allowed])?;
        self.remaining.set(self.remaining.get() - n as u64);
        Ok(n)
    }
}

fn read_array(
    reader: impl Read,
    limit: u64,
    mut visit: impl FnMut(Value) -> Result<()>,
) -> Result<()> {
    struct Records<'a, F> {
        remaining: &'a Cell<u64>,
        limit: u64,
        visit: &'a mut F,
        failure: &'a mut Option<Error>,
    }
    impl<'de, F: FnMut(Value) -> Result<()>> Visitor<'de> for Records<'_, F> {
        type Value = ();
        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            out.write_str("a legacy chat array")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
            loop {
                self.remaining.set(self.limit);
                let Some(record) = seq.next_element()? else {
                    return Ok(());
                };
                if let Err(error) = (self.visit)(record) {
                    *self.failure = Some(error);
                    return Err(de::Error::custom("invalid migration record"));
                }
            }
        }
    }
    let remaining = Cell::new(limit);
    let mut deserializer = serde_json::Deserializer::from_reader(Limited {
        reader: BufReader::with_capacity(64 * 1024, reader),
        remaining: &remaining,
    });
    let mut failure = None;
    let parsed = serde::Deserializer::deserialize_seq(
        &mut deserializer,
        Records {
            remaining: &remaining,
            limit,
            visit: &mut visit,
            failure: &mut failure,
        },
    );
    if let Some(failure) = failure {
        return Err(failure);
    }
    if remaining.get() == 0 {
        return Err(fail(
            "RECORD_BUDGET",
            "legacy chat exceeds the streaming record budget",
        ));
    }
    parsed.map_err(|_| {
        fail(
            "INVALID_CHAT",
            "legacy chat array is damaged or exceeds the record limit",
        )
    })?;
    deserializer.end().map_err(|_| {
        fail(
            "INVALID_CHAT",
            "unexpected data after the legacy chat array",
        )
    })
}
