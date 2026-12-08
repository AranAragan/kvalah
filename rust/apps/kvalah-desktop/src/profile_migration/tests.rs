use super::*;
use std::fs;
use std::io::Write;

struct Fixture {
    _root: tempfile::TempDir,
    source: PathBuf,
    dest: PathBuf,
    messages: Value,
}

fn write_json(path: &Path, value: &Value) {
    fs::write(path, json_bytes(value).unwrap()).unwrap();
}

impl Fixture {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let source = root.join("node-profile");
        let dest = root.join("native-v3");
        for part in [
            "data/chats",
            "data/trash",
            "data/uploads",
            "data/compute-v2/outbox",
        ] {
            fs::create_dir_all(source.join(part)).unwrap();
        }
        fs::write(
            source.join("data/compute-v2/outbox/original"),
            b"synthetic active lease",
        )
        .unwrap();
        fs::create_dir(source.join("data/credentials")).unwrap();
        fs::write(source.join("data/uploads/attach-one"), "текст").unwrap();
        fs::write(source.join("data/uploads/attach-one.txt"), "видимый текст").unwrap();
        fs::write(source.join("data/uploads/attach-two"), [0u8, 255, 28]).unwrap();
        fs::write(source.join("data/uploads/orphan"), b"not referenced").unwrap();
        let messages = json!([
            {"id":"message-a","role":"user","content":"Привет — 작업","time":11,
                "attachments":[{"id":"attach-one","size":10,"name":"пример.txt","kind":"text"}]},
            {"id":"message-b","role":"assistant","content":"Partial output","time":12,
                "partial":true,"thinking":"kept","unknownData": [3, 2, 1]}
        ]);
        write_json(
            &source.join("data/chats/chat-a.json"),
            &json!({
                "id":"chat-a","title":"Unicode ⇢","created":10,"updated":12,"taskStatus":"running",
                "messages":messages,"uploads":[{"id":"attach-two","size":3,"kind":"binary"}],
                "project":{"path":"outside-workspace"},
                "workflow":{"terminalReportPending":true,"phase":"running","managedFiles":{"PLAN.md":"PLAN.md"}}
            }),
        );
        write_json(
            &source.join("data/chats/chat-b.json"),
            &json!({
                "id":"chat-b","title":"second","created":20,"updated":22,"messages":[]
            }),
        );
        write_json(
            &source.join("data/trash/chat-old.json"),
            &json!({
                "id":"chat-old","title":"archived","created":8,"updated":9,"deletedAt":15,"messages":[]
            }),
        );
        write_json(
            &source.join("data/settings.json"),
            &json!({
                "provider":"ollama","model":"synthetic-local","ollamaUrl":"http://127.0.0.1:11434",
                "context":4096,"apiKey":"synthetic-secret-placeholder","allowRules":{"outside":true},
                "approvalMode":"full","workspace":"external","computeV2":true,"temperature":0.3
            }),
        );
        write_json(
            &source.join("language.json"),
            &json!({"language":"uk","source":"user"}),
        );
        Self {
            _root: scratch,
            source,
            dest,
            messages,
        }
    }
    fn location(&self) -> Location {
        Location::open(&self.source, &self.dest).unwrap()
    }
    fn plan(&self, limits: Limits) -> (Location, Sha256Digest) {
        let location = self.location();
        let (_, snapshot) = inspect(&location, limits).unwrap();
        (location, snapshot.plan.id().unwrap())
    }
}

#[test]
fn migration_preserves_messages_archives_and_attachments_across_reopen() {
    let f = Fixture::new();
    let limits = Limits::default();
    let original = fs::read(f.source.join("data/chats/chat-a.json")).unwrap();
    let original_settings = fs::read(f.source.join("data/settings.json")).unwrap();
    let (location, plan) = f.plan(limits);
    assert!(!f.dest.exists());
    assert!(
        fs::read_dir(f.dest.parent().unwrap())
            .unwrap()
            .all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".kvalah-m1-")
            })
    );
    assert_eq!(
        apply(&location, limits, plan, false, |_| Ok(())).unwrap()["status"],
        "APPLIED"
    );
    let profile = f.dest.join("rust-storage");
    for _ in 0..2 {
        let store = ChatStore::open(&profile).unwrap();
        let chats = store.list().unwrap();
        assert_eq!(
            chats
                .iter()
                .map(|chat| chat["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["chat-b", "chat-a"]
        );
        let primary = &chats[1];
        assert_eq!(primary["messages"], f.messages);
        assert_eq!(primary["taskStatus"], "interrupted");
        assert!(primary["workflow"].is_null());
        assert_eq!(
            primary["m1Import"]["workflow"]["terminalReportPending"],
            true
        );
        assert_eq!(primary["m1Import"]["project"]["path"], "outside-workspace");
        assert!(
            store
                .attachment("attach-two", false, None)
                .unwrap()
                .is_string()
        );
        let archive: Value =
            serde_json::from_slice(&fs::read(profile.join("trash/chat-old.json")).unwrap())
                .unwrap();
        assert_eq!(archive["deletedAt"], 15);
    }
    for name in ["attach-one", "attach-one.txt", "attach-two"] {
        assert_eq!(
            fs::read(profile.join("uploads").join(name)).unwrap(),
            fs::read(f.source.join("data/uploads").join(name)).unwrap()
        );
    }
    let settings = fs::read_to_string(profile.join("settings.json")).unwrap();
    let manifest = fs::read_to_string(f.dest.join(PUBLISHED)).unwrap();
    assert!(!settings.contains("synthetic-secret-placeholder"));
    assert!(!manifest.contains("synthetic-secret-placeholder"));
    assert!(manifest.contains("Provider credential"));
    assert!(manifest.contains("Compute"));
    assert!(!profile.join("compute-v2").exists());
    assert_eq!(
        fs::read(f.source.join("data/chats/chat-a.json")).unwrap(),
        original
    );
    assert_eq!(
        fs::read(f.source.join("data/settings.json")).unwrap(),
        original_settings
    );
    let store = ChatStore::open(&profile).unwrap();
    store
        .save(&json!({"id":"new", "title":"new Native history","messages":[]}))
        .unwrap();
    assert_eq!(
        apply(&location, limits, plan, false, |_| Ok(())).unwrap()["status"],
        "ALREADY_APPLIED"
    );
    assert_eq!(store.list().unwrap().len(), 3);
    assert_eq!(
        manage(&location, "rollback", plan).unwrap_err().code,
        "ALREADY_APPLIED"
    );
}

#[test]
fn cancellation_resume_and_pre_publish_interruption_keep_source_and_stage() {
    let f = Fixture::new();
    let limits = Limits::default();
    let (location, plan) = f.plan(limits);
    let error = apply(&location, limits, plan, false, |phase| {
        if phase == "chat" {
            manage(&location, "cancel", plan)?;
        }
        Ok(())
    })
    .unwrap_err();
    assert_eq!(error.code, "CANCELLED");
    assert!(!f.dest.exists());
    let partial = f.dest.parent().unwrap().join(&location.staging);
    assert!(partial.join("rust-storage/chats/chat-a.json").exists());
    fs::write(
        partial.join("rust-storage/chats/creating-0a123456789abcde0a123456789abcde"),
        b"temporary",
    )
    .unwrap();
    let error = apply(&location, limits, plan, true, |phase| {
        if phase == "before_publish" {
            return Err(fail("INTERRUPTED", "fixture interruption"));
        }
        Ok(())
    })
    .unwrap_err();
    assert_eq!(error.code, "INTERRUPTED");
    assert!(!f.dest.exists());
    assert!(partial.join(PUBLISHED).is_file());
    assert_eq!(
        apply(&location, limits, plan, true, |_| Ok(())).unwrap()["status"],
        "APPLIED"
    );
    assert!(!partial.exists());
}

#[test]
fn rollback_preserves_conflicting_profile_and_does_not_overwrite() {
    let f = Fixture::new();
    let limits = Limits::default();
    let (location, plan) = f.plan(limits);
    apply(&location, limits, plan, false, |_| {
        Err(fail("INTERRUPTED", "fixture"))
    })
    .unwrap_err();
    let receipt = manage(&location, "rollback", plan).unwrap();
    let retained = f
        .dest
        .parent()
        .unwrap()
        .join(receipt["retained"].as_str().unwrap());
    assert!(retained.is_dir());
    let path = f.dest.join("rust-storage/chats");
    fs::create_dir_all(&path).unwrap();
    let sentinel = path.join("chat-a.json");
    fs::write(&sentinel, b"another profile").unwrap();
    let error = apply(&location, limits, plan, false, |_| Ok(())).unwrap_err();
    assert_eq!(error.code, "DESTINATION_CONFLICT");
    let tmp = ".exclusive-test-source";
    location.parent.create_directory(tmp).unwrap();
    assert!(
        location
            .parent
            .publish_directory(tmp, &location.name)
            .is_err()
    );
    assert_eq!(fs::read(sentinel).unwrap(), b"another profile");
}

#[test]
fn stale_plan_and_a_competing_importer_cannot_publish() {
    let f = Fixture::new();
    let limits = Limits::default();
    let (location, plan) = f.plan(limits);
    let owner = location.parent.lock_file(&location.lock).unwrap();
    owner.try_lock().unwrap();
    assert_eq!(
        apply(&location, limits, plan, false, |_| Ok(()))
            .unwrap_err()
            .code,
        "MIGRATION_BUSY"
    );
    drop(owner);
    fs::write(f.source.join("data/uploads/attach-one"), "новое").unwrap();
    assert_eq!(
        apply(&location, limits, plan, false, |_| Ok(()))
            .unwrap_err()
            .code,
        "SOURCE_CHANGED"
    );
    assert!(!f.dest.exists());
}

#[test]
fn bad_chat_unsafe_attachment_or_unknown_profile_is_explicit() {
    let f = Fixture::new();
    let location = f.location();
    let path = f.source.join("data/chats/chat-a.json");
    let original = fs::read(&path).unwrap();
    fs::write(&path, b"{broken").unwrap();
    assert_eq!(
        inspect(&location, Limits::default()).err().unwrap().code,
        "INVALID_SCHEMA"
    );
    let mut invalid: Value = serde_json::from_slice(&original).unwrap();
    invalid["uploads"][0]["id"] = json!("../outside");
    write_json(&path, &invalid);
    assert_eq!(
        inspect(&location, Limits::default()).err().unwrap().code,
        "INVALID_ATTACHMENT"
    );
    fs::write(&path, original).unwrap();
    let entry = f.source.join("data/uploads/attach-one");
    fs::remove_file(&entry).unwrap();
    assert_eq!(
        inspect(&location, Limits::default()).err().unwrap().code,
        "ATTACHMENT_MISSING"
    );
    let unknown = f.dest.parent().unwrap().join("unknown");
    fs::create_dir(&unknown).unwrap();
    let unknown = Location::open(&unknown, &f.dest).unwrap();
    assert_eq!(
        inspect(&unknown, Limits::default()).err().unwrap().code,
        "UNKNOWN_SCHEMA"
    );
}

#[test]
fn node_writer_and_disk_budget_leave_source_and_destination_alone() {
    let f = Fixture::new();
    let location = f.location();
    let marker = f.source.join("data/.kvalah-node-123-test.writer");
    fs::write(&marker, b"kvalah-node-writer/1\n").unwrap();
    assert_eq!(
        inspect(&location, Limits::default()).err().unwrap().code,
        "SOURCE_REQUIRES_QUIESCENCE"
    );
    fs::remove_file(marker).unwrap();
    let limits = Limits {
        disk: 32,
        ..Limits::default()
    };
    let (_, plan) = f.plan(limits);
    assert_eq!(
        apply(&location, limits, plan, false, |_| Ok(()))
            .unwrap_err()
            .code,
        "DISK_BUDGET"
    );
    assert!(!f.dest.exists());
    let (_, plan) = f.plan(Limits::default());
    assert_eq!(
        apply(&location, Limits::default(), plan, false, |_| Ok(())).unwrap()["status"],
        "APPLIED"
    );
}

#[test]
#[cfg(windows)]
fn sharing_violation_is_recoverable_without_replacing_any_profile() {
    use std::os::windows::fs::OpenOptionsExt;
    let f = Fixture::new();
    let limits = Limits::default();
    let (location, plan) = f.plan(limits);
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(f.source.join("data/chats/chat-a.json"))
        .unwrap();
    assert!(apply(&location, limits, plan, false, |_| Ok(())).is_err());
    assert!(!f.dest.exists());
    drop(held);
    assert_eq!(
        apply(&location, limits, plan, false, |_| Ok(())).unwrap()["status"],
        "APPLIED"
    );
}

#[test]
fn legacy_array_streams_over_total_record_budget_and_resumes() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let source = root.join("legacy-data");
    fs::create_dir(&source).unwrap();
    let target = root.join("native");
    let mut file = File::create(source.join("chats.json")).unwrap();
    file.write_all(b"[").unwrap();
    let text = "λ".repeat(131_072);
    for i in 0..32 {
        if i != 0 {
            file.write_all(b",").unwrap();
        }
        serde_json::to_writer(
            &mut file,
            &json!({
                "id":format!("chat-{i}"),"title":"legacy","updated":i,
                "messages":[{"role":"user","content":text}]
            }),
        )
        .unwrap();
    }
    file.write_all(b"]").unwrap();
    drop(file);
    let where_ = Location::open(&source, &target).unwrap();
    let limits = Limits {
        record: MIB,
        ..Limits::default()
    };
    let (_, s) = inspect(&where_, limits).unwrap();
    assert!(s.plan.bytes > 8 * MIB);
    assert_eq!(s.plan.chats, 32);
    let id = s.plan.id().unwrap();
    assert_eq!(
        apply(&where_, limits, id, false, |_| Ok(())).unwrap()["status"],
        "APPLIED"
    );
    assert!(source.join("chats.json").is_file());
    assert!(!source.join("chats.json.migrated").exists());
    assert_eq!(
        fs::read_dir(target.join("rust-storage/chats"))
            .unwrap()
            .count(),
        32
    );
}
