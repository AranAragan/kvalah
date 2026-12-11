//! M1-A local export of the portable Node profile into a new Native profile.
mod snapshot;

pub(crate) fn require_closed_node(directories: &[&Directory]) -> io::Result<()> {
    snapshot::check_quiescence(directories).map_err(|error| io::Error::other(error.code))
}
#[cfg(test)]
mod tests;

use kvalah_agent::store::ChatStore;
use kvalah_core::{ErrorCode, Sha256Digest};
use kvalah_storage::Directory;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use snapshot::{ChatFormat, Source};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const MAX_OBJECTS: usize = 20_000;
const MIB: u64 = 1 << 20;
const PLAN_FORMAT: &str = "kvalah-profile-migration/1";
const TX: &str = ".m1-transaction.json";
const PUBLISHED: &str = "migration.json";

#[derive(Debug)]
struct Error {
    code: &'static str,
    detail: &'static str,
}

type Result<T> = std::result::Result<T, Error>;

fn fail(code: &'static str, detail: &'static str) -> Error {
    Error { code, detail }
}

impl From<kvalah_core::KvalahError> for Error {
    fn from(error: kvalah_core::KvalahError) -> Self {
        if error.code == ErrorCode::TooLarge {
            fail("RECORD_BUDGET", "a profile member exceeds its size limit")
        } else if error.code == ErrorCode::HashMismatch {
            fail(
                "UNSAFE_MEMBER",
                "a member is not a confined regular file or its content changed",
            )
        } else {
            fail(
                error.code.name(),
                "could not access or verify a profile member",
            )
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::Interrupted => {
                fail("CANCELLED", "migration was cancelled before publication")
            }
            io::ErrorKind::PermissionDenied | io::ErrorKind::WouldBlock => {
                fail("PROFILE_BUSY", "a profile member is locked or inaccessible")
            }
            _ => fail(
                "PROFILE_IO",
                "profile I/O failed; the published destination was not replaced",
            ),
        }
    }
}

#[derive(Clone, Copy, Serialize)]
struct Limits {
    record: u64,
    total: u64,
    disk: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            record: 8 * MIB,
            total: 16_384 * MIB,
            disk: 17_408 * MIB,
        }
    }
}

#[derive(Serialize)]
struct Object {
    category: String,
    file: String,
    source_id: String,
    destination_id: String,
    source_sha256: Sha256Digest,
    destination_sha256: Sha256Digest,
    bytes: u64,
    status: &'static str,
}

impl Object {
    fn content(
        category: &str,
        file: &str,
        id: &str,
        source: Sha256Digest,
        prepared: &[u8],
    ) -> Self {
        Self::new(
            category,
            file,
            id,
            source,
            digest(prepared),
            prepared.len() as u64,
        )
    }

    fn blob(file: &str, id: &str, sha: Sha256Digest, bytes: u64) -> Self {
        Self::new("uploads", file, id, sha, sha, bytes)
    }

    fn new(
        category: &str,
        file: &str,
        id: &str,
        source: Sha256Digest,
        destination: Sha256Digest,
        bytes: u64,
    ) -> Self {
        Self {
            category: category.to_owned(),
            file: file.to_owned(),
            source_id: id.to_owned(),
            destination_id: id.to_owned(),
            source_sha256: source,
            destination_sha256: destination,
            bytes,
            status: "ready",
        }
    }
}

#[derive(Serialize)]
struct Plan {
    format: &'static str,
    origin: &'static str,
    source: String,
    destination: String,
    limits: Limits,
    array_sha256: Option<Sha256Digest>,
    chats: usize,
    archived: usize,
    attachments: usize,
    unreferenced_uploads: usize,
    bytes: u64,
    objects: BTreeMap<String, Object>,
    compatibility: BTreeMap<String, String>,
}

impl Plan {
    fn new(source: &Path, destination: &Path, origin: &'static str, limits: Limits) -> Self {
        Self {
            format: PLAN_FORMAT,
            origin,
            source: display(source),
            destination: display(destination),
            limits,
            array_sha256: None,
            chats: 0,
            archived: 0,
            attachments: 0,
            unreferenced_uploads: 0,
            bytes: 0,
            objects: BTreeMap::new(),
            compatibility: BTreeMap::new(),
        }
    }

    fn insert(&mut self, object: Object) -> Result<()> {
        self.bytes = self
            .bytes
            .checked_add(object.bytes)
            .ok_or_else(|| fail("PROFILE_BUDGET", "profile size is out of range"))?;
        if self.bytes > self.limits.total || self.objects.len() >= MAX_OBJECTS {
            return Err(fail(
                "PROFILE_BUDGET",
                "profile exceeds the migration budget",
            ));
        }
        let key = format!("{}/{}", object.category, object.file);
        if self.objects.insert(key, object).is_some() {
            return Err(fail(
                "CHAT_ID_CONFLICT",
                "two inputs write the same Native record",
            ));
        }
        Ok(())
    }

    fn id(&self) -> Result<Sha256Digest> {
        let value = serde_json::to_value(self)
            .map_err(|_| fail("INVALID_SCHEMA", "could not encode migration plan"))?;
        Ok(digest(&json_bytes(&value)?))
    }
}

struct Snapshot {
    plan: Plan,
    format: ChatFormat,
    settings: Vec<u8>,
    language: Option<Vec<u8>>,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Transaction {
    format: String,
    plan_id: Sha256Digest,
    source: String,
    destination: String,
}

struct Location {
    source: PathBuf,
    destination: PathBuf,
    parent: Directory,
    name: String,
    staging: String,
    lock: String,
}

impl Location {
    fn open(source: &Path, destination: &Path) -> Result<Self> {
        if !source.is_absolute() || !destination.is_absolute() {
            return Err(fail(
                "ABSOLUTE_PATH_REQUIRED",
                "provide absolute source and destination paths",
            ));
        }
        // Open the actual final directory without following a symbolic link.
        Directory::open(source)?;
        let source = source.canonicalize()?;
        let parent_path = destination.parent().ok_or_else(|| {
            fail(
                "INVALID_DESTINATION",
                "destination needs an existing parent",
            )
        })?;
        let parent = Directory::open(parent_path)?;
        let parent_path = parent_path.canonicalize()?;
        let name = destination
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| {
                n.len() <= 140
                    && !n.ends_with(['.', ' '])
                    && !n.starts_with(".kvalah-m1-")
                    && !n.contains(['\\', '/', ':', '\0'])
            })
            .ok_or_else(|| {
                fail(
                    "INVALID_DESTINATION",
                    "choose a new isolated profile directory name",
                )
            })?
            .to_owned();
        let destination = parent_path.join(&name);
        if destination.starts_with(&source) || source.starts_with(&destination) {
            return Err(fail(
                "OVERLAPPING_PROFILES",
                "source and destination must be separate directories",
            ));
        }
        let key = digest(name.to_lowercase().as_bytes()).to_string();
        Ok(Self {
            source,
            destination,
            parent,
            name,
            staging: format!(".kvalah-m1-stage-{key}"),
            lock: format!(".kvalah-m1-lock-{key}"),
        })
    }

    fn transaction(&self, plan_id: Sha256Digest) -> Transaction {
        Transaction {
            format: "kvalah-profile-transaction/1".into(),
            plan_id,
            source: display(&self.source),
            destination: display(&self.destination),
        }
    }

    fn cancel_name(&self, plan: Sha256Digest) -> String {
        format!("{}-cancel-{plan}", self.staging)
    }

    fn ready(&self, expected: Sha256Digest) -> Result<bool> {
        let existing = match self.parent.child(&self.name, false) {
            Ok(profile) => profile,
            Err(error) if error.code == ErrorCode::NotFound => return Ok(false),
            Err(_) => {
                return Err(fail(
                    "DESTINATION_CONFLICT",
                    "destination already exists or is unsafe",
                ));
            }
        };
        let bytes = read(&existing, PUBLISHED, 32 * MIB)?.ok_or_else(|| {
            fail(
                "DESTINATION_CONFLICT",
                "destination already contains another profile",
            )
        })?;
        let marker: Value = parse(&bytes, "invalid migration publication")?;
        if marker["format"] == PLAN_FORMAT
            && marker["state"] == "VERIFIED"
            && marker["plan_id"] == json!(expected)
            && marker["plan"]["source"] == display(&self.source)
            && marker["plan"]["destination"] == display(&self.destination)
            && digest(&json_bytes(&marker["plan"])?) == expected
            && read_transaction(&existing)? == self.transaction(expected)
        {
            Ok(true)
        } else {
            Err(fail(
                "DESTINATION_CONFLICT",
                "destination belongs to another migration",
            ))
        }
    }
}

fn read_transaction(dir: &Directory) -> Result<Transaction> {
    let bytes = read(dir, TX, 64 * 1024)?.ok_or_else(|| {
        fail(
            "STAGING_OWNERSHIP_UNCONFIRMED",
            "staging predates a verified transaction and has been retained",
        )
    })?;
    parse(&bytes, "invalid migration transaction")
}

fn display(path: &Path) -> String {
    crate::http::settings::display_path(path)
}

fn digest(bytes: &[u8]) -> Sha256Digest {
    Sha256Digest::from_bytes(Sha256::digest(bytes).into())
}

fn json_bytes(value: &impl Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec(value)
        .map_err(|_| fail("INVALID_SCHEMA", "could not encode a migration record"))
}

fn parse<T: DeserializeOwned>(data: &[u8], detail: &'static str) -> Result<T> {
    serde_json::from_slice(data).map_err(|_| fail("INVALID_SCHEMA", detail))
}

fn read(dir: &Directory, name: &str, limit: u64) -> Result<Option<Vec<u8>>> {
    Ok(dir.read(name, limit)?)
}

fn file_digest(
    mut file: File,
    limit: u64,
    check: &mut impl FnMut() -> Result<()>,
) -> Result<(Sha256Digest, u64)> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut count = 0_u64;
    loop {
        check()?;
        let got = file.read(&mut buffer)?;
        if got == 0 {
            break;
        }
        count += got as u64;
        if count > limit {
            return Err(fail(
                "RECORD_BUDGET",
                "one profile file exceeds its size limit",
            ));
        }
        hash.update(&buffer[..got]);
    }
    Ok((Sha256Digest::from_bytes(hash.finalize().into()), count))
}

fn inspect(location: &Location, limits: Limits) -> Result<(Source, Snapshot)> {
    let source = Source::open(&location.source)?;
    let snapshot = snapshot::inspect(&source, &location.source, &location.destination, limits)?;
    Ok((source, snapshot))
}

struct Staged<'a> {
    root: Directory,
    profile: Directory,
    shell: Directory,
    chats: Directory,
    trash: Directory,
    uploads: Directory,
    catalogue: Directory,
    store: ChatStore,
    control: &'a Directory,
    cancel_name: String,
}

impl<'a> Staged<'a> {
    fn open(root: Directory, location: &'a Location, expected: Sha256Digest) -> Result<Self> {
        let profile = root.child("rust-storage", true)?;
        let shell = root.child("rust-storage-shell", true)?;
        let chats = profile.child("chats", true)?;
        let trash = profile.child("trash", true)?;
        let uploads = profile.child("uploads", true)?;
        let catalogue = profile.child("history-catalog-v1", true)?;
        let store = ChatStore::open_records(root.child("rust-storage", false)?)?;
        Ok(Self {
            root,
            profile,
            shell,
            chats,
            trash,
            uploads,
            catalogue,
            store,
            control: &location.parent,
            cancel_name: location.cancel_name(expected),
        })
    }

    fn cancelled(&self) -> Result<()> {
        if read(self.control, &self.cancel_name, 128)?.is_some() {
            return Err(fail(
                "CANCELLED",
                "migration paused; the same plan can be resumed or rolled back",
            ));
        }
        Ok(())
    }

    fn recover_writes(&self, plan: &Plan) -> Result<()> {
        for (dir, category) in [
            (&self.root, ""),
            (&self.profile, "profile"),
            (&self.shell, "shell"),
            (&self.chats, "chats"),
            (&self.trash, "trash"),
            (&self.uploads, "uploads"),
            (&self.catalogue, "catalogue"),
        ] {
            for (name, kind) in dir.entries_bounded(MAX_OBJECTS)? {
                let owned_temporary = ["creating-", "verified-", "writing-"].iter().any(|prefix| {
                    name.strip_prefix(prefix).is_some_and(|tail| {
                        tail.len() == 32
                            && tail
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    })
                });
                if owned_temporary
                    && kind == "file"
                    && !plan.objects.contains_key(&format!("{category}/{name}"))
                {
                    dir.remove(&name)?;
                }
            }
        }
        Ok(())
    }

    fn directory(&self, category: &str) -> &Directory {
        match category {
            "profile" => &self.profile,
            "shell" => &self.shell,
            "chats" => &self.chats,
            "trash" => &self.trash,
            "uploads" => &self.uploads,
            _ => unreachable!("migration category"),
        }
    }

    fn matched(&self, object: &Object) -> Result<bool> {
        match self.directory(&object.category).open_file(&object.file) {
            Ok(file) => {
                let (digest, len) = file_digest(file, object.bytes, &mut || self.cancelled())?;
                if digest != object.destination_sha256 || len != object.bytes {
                    return Err(fail(
                        "STAGED_CONFLICT",
                        "an existing staged record differs from this plan",
                    ));
                }
                Ok(true)
            }
            Err(error) if error.code == ErrorCode::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn write(&self, object: &Object, bytes: &[u8]) -> Result<()> {
        self.cancelled()?;
        if digest(bytes) != object.destination_sha256 || bytes.len() as u64 != object.bytes {
            return Err(fail(
                "SOURCE_CHANGED",
                "record changed after the plan was checked",
            ));
        }
        if !self.matched(object)? {
            self.directory(&object.category)
                .create(&object.file, bytes)?;
        }
        Ok(())
    }

    fn write_chat(&self, object: &Object, record: &Value) -> Result<()> {
        let bytes = json_bytes(record)?;
        let archive = object.category == "trash";
        self.cancelled()?;
        if bytes.len() as u64 != object.bytes || digest(&bytes) != object.destination_sha256 {
            return Err(fail(
                "SOURCE_CHANGED",
                "chat data changed after the plan was checked",
            ));
        }
        if self.matched(object)? {
            self.store.index_verified(record, archive)?;
        } else if archive {
            self.store.create_archive(record)?;
        } else {
            self.store.create_record(record)?;
        }
        Ok(())
    }

    fn verify(&self, plan: &Plan) -> Result<()> {
        check_members(
            &self.root,
            &[
                (TX, "file"),
                (PUBLISHED, "file"),
                ("rust-storage", "directory"),
                ("rust-storage-shell", "directory"),
            ],
        )?;
        check_members(
            &self.profile,
            &[
                ("chats", "directory"),
                ("trash", "directory"),
                ("uploads", "directory"),
                ("history-catalog-v1", "directory"),
                ("settings.json", "file"),
            ],
        )?;
        for category in ["chats", "trash", "uploads", "shell"] {
            for (name, kind) in self.directory(category).entries_bounded(MAX_OBJECTS)? {
                if kind != "file" || !plan.objects.contains_key(&format!("{category}/{name}")) {
                    return Err(fail(
                        "STAGED_CONFLICT",
                        "unrecognized data in the staged Native profile",
                    ));
                }
            }
        }
        for object in plan.objects.values() {
            if !self.matched(object)? {
                return Err(fail(
                    "STAGED_CONFLICT",
                    "a verified record is missing in the staged Native profile",
                ));
            }
        }
        for (name, kind) in self.catalogue.entries_bounded(MAX_OBJECTS)? {
            let planned = name
                .strip_prefix("live-")
                .map(|id| format!("chats/{id}"))
                .or_else(|| {
                    name.strip_prefix("archive-")
                        .map(|id| format!("trash/{id}"))
                });
            if kind != "file" || !planned.is_some_and(|name| plan.objects.contains_key(&name)) {
                return Err(fail(
                    "STAGED_CONFLICT",
                    "unrecognized catalogue entry in the staged profile",
                ));
            }
        }
        Ok(())
    }
}

fn check_members(dir: &Directory, allowed: &[(&str, &str)]) -> Result<()> {
    for (name, kind) in dir.entries_bounded(MAX_OBJECTS)? {
        if !allowed.contains(&(name.as_str(), kind)) {
            return Err(fail(
                "STAGED_CONFLICT",
                "unexpected data in the migration staging directory",
            ));
        }
    }
    Ok(())
}

struct Cancellable<'a> {
    file: File,
    staged: &'a Staged<'a>,
}

impl Read for Cancellable<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.staged
            .cancelled()
            .map_err(|err| io::Error::other(err.code))?;
        self.file.read(output)
    }
}

struct MigrationLock(File);

impl MigrationLock {
    fn acquire(location: &Location) -> Result<Self> {
        let file = location.parent.lock_file(&location.lock)?;
        file.try_lock()
            .map_err(|_| fail("MIGRATION_BUSY", "another importer owns this destination"))?;
        Ok(Self(file))
    }
}

impl Drop for MigrationLock {
    fn drop(&mut self) {
        // A Unix subprocess can temporarily inherit the descriptor during startup.
        let _ = self.0.unlock();
    }
}

fn apply(
    location: &Location,
    limits: Limits,
    expected: Sha256Digest,
    resume: bool,
    mut checkpoint: impl FnMut(&str) -> Result<()>,
) -> Result<Value> {
    let _lock = MigrationLock::acquire(location)?;
    if location.ready(expected)? {
        return Ok(
            json!({"status":"ALREADY_APPLIED","plan_id":expected,"destination":display(&location.destination)}),
        );
    }
    let (source, snapshot) = inspect(location, limits)?;
    let plan = snapshot.plan;
    let verified = plan.id()?;
    if verified != expected {
        return Err(fail(
            "SOURCE_CHANGED",
            "source or limits changed since the dry-run",
        ));
    }
    let required = plan
        .bytes
        .saturating_add((plan.objects.len() as u64 + 24) * 16 * 1024);
    let available = location.parent.available_space()?;
    if required > limits.disk {
        return Err(fail(
            "DISK_BUDGET",
            "destination volume does not have the requested staging budget",
        ));
    }
    let transaction = location.transaction(expected);
    let existing = snapshot::optional_dir(&location.parent, &location.staging)?;
    if existing.is_none() && u128::from(required) > available {
        return Err(fail(
            "DISK_BUDGET",
            "destination volume does not have the requested staging budget",
        ));
    }
    let root = if let Some(existing) = existing {
        if read_transaction(&existing)? != transaction {
            return Err(fail(
                "STAGING_CONFLICT",
                "staging belongs to another source or plan",
            ));
        }
        if resume {
            location.parent.remove(&location.cancel_name(expected))?;
        }
        existing
    } else {
        // Only a directory with a complete transaction is published as the
        // stage. An interrupted, unreferenced bootstrap cannot become a
        // conflicting or implicitly owned stage on replay.
        let mut entropy = [0; 16];
        getrandom::fill(&mut entropy).map_err(io::Error::other)?;
        let nonce = digest(&entropy);
        let private = format!(".kvalah-m1-bootstrap-{nonce}");
        location.parent.create_directory(&private)?;
        checkpoint("bootstrap_mkdir")?;
        let fresh = location.parent.child(&private, false)?;
        let mut interrupted = Ok(());
        fresh.create_observed(TX, &json_bytes(&transaction)?, |phase| {
            if interrupted.is_ok() {
                interrupted = checkpoint(match phase {
                    "temporary" => "bootstrap_temporary",
                    "synced" => "bootstrap_synced",
                    _ => "bootstrap_linked",
                });
            }
        })?;
        interrupted?;
        drop(fresh);
        location
            .parent
            .publish_directory(&private, &location.staging)?;
        checkpoint("bootstrap_published")?;
        location.parent.child(&location.staging, false)?
    };
    let staged = Staged::open(root, location, expected)?;
    staged.cancelled()?;
    staged.recover_writes(&plan)?;
    if u128::from(required) > available {
        let mut additional = required;
        for object in plan.objects.values() {
            if staged.matched(object)? {
                additional = additional.saturating_sub(object.bytes + 16 * 1024);
            }
        }
        if u128::from(additional) > location.parent.available_space()? {
            return Err(fail(
                "DISK_BUDGET",
                "destination volume cannot fit the remaining staged data",
            ));
        }
    }
    let fetch = |key: &str| {
        plan.objects
            .get(key)
            .ok_or_else(|| fail("SOURCE_CHANGED", "a new object appeared after the dry-run"))
    };
    snapshot::walk_chats(
        &source,
        snapshot.format,
        limits,
        |record, archived, input_sha| {
            let category = if archived { "trash" } else { "chats" };
            let id = record["id"].as_str().expect("validated chat");
            let expected = fetch(&format!("{category}/{id}.json"))?;
            if expected.source_sha256 != input_sha {
                return Err(fail(
                    "SOURCE_CHANGED",
                    "a chat record changed during staging",
                ));
            }
            staged.write_chat(expected, &record)?;
            checkpoint("chat")
        },
    )?;
    if let Some(uploads) = snapshot::optional_dir(&source.data, "uploads")? {
        for object in plan
            .objects
            .values()
            .filter(|object| object.category == "uploads")
        {
            staged.cancelled()?;
            if !staged.matched(object)? {
                let file = uploads.open_file(&object.file)?;
                let reader = Cancellable {
                    file,
                    staged: &staged,
                };
                let copied = staged.uploads.create_verified(
                    &object.file,
                    reader,
                    object.destination_sha256,
                    object.bytes,
                );
                staged.cancelled()?;
                copied?;
            }
            checkpoint("attachment")?;
        }
    }
    staged.write(fetch("profile/settings.json")?, &snapshot.settings)?;
    if let Some(language) = &snapshot.language {
        staged.write(fetch("shell/language.json")?, language)?;
    }
    staged.cancelled()?;
    staged.verify(&plan)?;
    let confirmed = snapshot::inspect(&source, &location.source, &location.destination, limits)?;
    if confirmed.plan.id()? != expected {
        return Err(fail(
            "SOURCE_CHANGED",
            "source changed before atomic publication",
        ));
    }
    let manifest = json!({"format":PLAN_FORMAT,"state":"VERIFIED","plan_id":verified,"plan":plan});
    let manifest_bytes = json_bytes(&manifest)?;
    if let Some(old) = read(&staged.root, PUBLISHED, 32 * MIB)? {
        if old != manifest_bytes {
            return Err(fail(
                "STAGED_CONFLICT",
                "retained manifest differs from the checked plan",
            ));
        }
    } else {
        staged.root.create(PUBLISHED, &manifest_bytes)?;
    }
    checkpoint("before_publish")?;
    source.check_quiescence()?;
    staged.cancelled()?;
    drop(staged);
    location
        .parent
        .publish_directory(&location.staging, &location.name)?;
    Ok(json!({"status":"APPLIED","plan_id":verified,"destination":display(&location.destination)}))
}

fn manage(location: &Location, operation: &str, expected: Sha256Digest) -> Result<Value> {
    if location.ready(expected)? {
        return Err(fail(
            "ALREADY_APPLIED",
            "a published Native profile is outside rollback",
        ));
    }
    if operation == "cancel" {
        let stage = location.parent.child(&location.staging, false)?;
        if read_transaction(&stage)? != location.transaction(expected) {
            return Err(fail(
                "STAGING_CONFLICT",
                "staging belongs to a different plan",
            ));
        }
        location.parent.replace(
            &location.cancel_name(expected),
            expected.to_string().as_bytes(),
        )?;
        return Ok(json!({"status":"CANCEL_REQUESTED","plan_id":expected}));
    }
    let _lock = MigrationLock::acquire(location)?;
    {
        let stage = location.parent.child(&location.staging, false)?;
        if read_transaction(&stage)? != location.transaction(expected) {
            return Err(fail(
                "STAGING_CONFLICT",
                "staging belongs to a different plan",
            ));
        }
    }
    let retained = format!("{}-rolled-back-{}", location.staging, expected);
    location
        .parent
        .publish_directory(&location.staging, &retained)?;
    Ok(json!({"status":"ROLLED_BACK","retained":retained,"plan_id":expected}))
}

pub(crate) fn cli(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let result = request(args);
    let (output, success) = match result {
        Ok(output) => (output, true),
        Err(error) => (
            json!({"status":"BLOCKED","code":error.code,"detail":error.detail}),
            false,
        ),
    };
    println!("{}", output);
    if success {
        Ok(())
    } else {
        Err(io::Error::other("profile migration did not publish"))
    }
}

fn request(mut args: impl Iterator<Item = OsString>) -> Result<Value> {
    let usage = || {
        fail(
            "USAGE",
            "profile-migration plan|apply|cancel|rollback SOURCE DEST --offline [--plan SHA256] [--resume] [--record-mib N] [--disk-mib N]",
        )
    };
    let operation = args
        .next()
        .and_then(|arg| arg.into_string().ok())
        .ok_or_else(usage)?;
    if operation == "--help" {
        return Ok(json!({"usage":usage().detail}));
    }
    let source = PathBuf::from(args.next().ok_or_else(usage)?);
    let destination = PathBuf::from(args.next().ok_or_else(usage)?);
    let mut limits = Limits::default();
    let (mut offline, mut resume, mut expected) = (false, false, None);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--offline") if !offline => offline = true,
            Some("--resume") if !resume => resume = true,
            Some("--plan") if expected.is_none() => {
                expected = Some(
                    args.next()
                        .and_then(|arg| arg.to_str()?.parse().ok())
                        .ok_or_else(usage)?,
                );
            }
            Some(flag @ ("--record-mib" | "--disk-mib")) => {
                let found: u64 = args
                    .next()
                    .and_then(|arg| arg.to_str()?.parse().ok())
                    .ok_or_else(usage)?;
                if flag == "--record-mib" && (1..=32).contains(&found) {
                    limits.record = found * MIB;
                } else if flag == "--disk-mib" && (1..=65_536).contains(&found) {
                    limits.disk = found * MIB;
                } else {
                    return Err(usage());
                }
            }
            _ => return Err(usage()),
        }
    }
    if !offline {
        return Err(fail(
            "SOURCE_REQUIRES_QUIESCENCE",
            "confirm the source is a closed consistent snapshot with --offline",
        ));
    }
    let location = Location::open(&source, &destination)?;
    match (operation.as_str(), expected) {
        ("plan", None) if !resume => {
            let (_, snapshot) = inspect(&location, limits)?;
            let id = snapshot.plan.id()?;
            let existing = location.ready(id)?;
            Ok(
                json!({"status":if existing {"ALREADY_APPLIED"} else {"READY"},
                "plan_id":id,"plan":snapshot.plan}),
            )
        }
        ("apply", Some(expected)) => apply(&location, limits, expected, resume, |_| Ok(())),
        ("cancel" | "rollback", Some(expected)) if !resume => {
            manage(&location, &operation, expected)
        }
        _ => Err(usage()),
    }
}
