//! Stateful native tools confined to the Desktop laboratory workspace.
use crate::{
    command,
    context::prefix,
    git, patch,
    runtime::{TurnError, now},
    search, store,
    workflow::{self, rows, text},
    workspace::{Workspace, digest},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{StreamExt, stream};
use kvalah_core::ErrorCode;
use kvalah_storage::Directory;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    future::Future,
    io,
    path::{Component, Path, PathBuf},
    sync::{LazyLock, OnceLock},
};

const MAX_EDIT: u64 = 16 << 20;
const DENIED: &str =
    "Пользователь не разрешил действие. Не повторяй его и не обходи отказ другими инструментами.";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReportOwner {
    version: u8,
    generation: u64,
    chat: String,
    workflow: String,
}

impl ReportOwner {
    fn load(book: &Directory) -> io::Result<Option<Self>> {
        let Some(bytes) = book.read("current.json", 4096).map_err(io::Error::other)? else {
            return Ok(None);
        };
        let owner: Self = serde_json::from_slice(&bytes)?;
        if owner.version != 1 || owner.generation == 0 || !store::valid_id(&owner.chat) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid project report authority",
            ));
        }
        Ok(Some(owner))
    }

    fn matches(&self, chat: &Value) -> bool {
        self.same_workflow(chat)
            && chat["workflow"]["reportGeneration"].as_u64() == Some(self.generation)
    }

    fn same_workflow(&self, chat: &Value) -> bool {
        chat["id"] == self.chat && text(&chat["workflow"]["id"]) == self.workflow
    }

    fn claim(book: &Directory, chat: &mut Value, previous: Option<&Self>) -> io::Result<()> {
        let id = text(&chat["id"]);
        let workflow_id = text(&chat["workflow"]["id"]);
        if !store::valid_id(id) || workflow_id.len() > 256 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid report owner",
            ));
        }
        let generation = previous
            .map_or(0, |owner| owner.generation)
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Project report generation exhausted"))?;
        let owner = Self {
            version: 1,
            generation,
            chat: id.into(),
            workflow: workflow_id.into(),
        };
        book.replace("current.json", &serde_json::to_vec(&owner)?)
            .map_err(io::Error::other)?;
        chat["workflow"]["reportGeneration"] = json!(generation);
        if let Some(workflow) = chat["workflow"].as_object_mut() {
            workflow.remove("reportAuthority");
        }
        Ok(())
    }
}

struct ReportLock(fs::File);

impl Drop for ReportLock {
    fn drop(&mut self) {
        // An in-flight fork can retain the open file until exec closes its
        // descriptor. Release the lock at the end of the report transaction.
        let _ = self.0.unlock();
    }
}

fn lock_reports(book: &Directory) -> io::Result<ReportLock> {
    let lock = book.lock_file(".writer").map_err(io::Error::other)?;
    lock.try_lock().map_err(io::Error::other)?;
    Ok(ReportLock(lock))
}

#[cfg(all(test, unix))]
mod report_lock_tests {
    use super::{Directory, lock_reports};

    #[test]
    fn report_lock_is_released_while_a_duplicate_descriptor_is_open() {
        let profile = tempfile::tempdir().unwrap();
        let book = Directory::open(profile.path()).unwrap();
        let owner = lock_reports(&book).unwrap();
        let inherited = owner.0.try_clone().unwrap();
        let next = book.lock_file(".writer").unwrap();
        assert!(matches!(
            next.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(owner);
        next.try_lock()
            .expect("a retained descriptor must not hold the previous report lock");
        next.unlock().unwrap();
        drop(inherited);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Denied,
    Once,
    Always,
}

pub struct BatchCompletion {
    pub device: String,
    pub content: String,
    pub reason: String,
}

pub trait ToolHost: Sync {
    fn next_id(&self) -> String;
    fn cancelled(&self) -> bool;
    fn shell_phase(&self, _phase: &'static str, _pid: Option<u32>) {}
    fn approve(
        &self,
        name: &str,
        args: Value,
    ) -> impl Future<Output = Result<Approval, TurnError>> + Send;
    fn terminal(
        &self,
        kind: &str,
        text: String,
    ) -> impl Future<Output = Result<(), TurnError>> + Send;
    fn store_approval_rule(
        &self,
        _project: &Path,
        _rule: &str,
    ) -> impl Future<Output = Result<(), TurnError>> + Send {
        async {
            Err(TurnError::message(
                "Сохранение постоянных разрешений не поддерживается этим профилем.",
            ))
        }
    }
    fn distributed(
        &self,
        _call: &Value,
        _project: &Path,
    ) -> impl Future<Output = Result<Value, TurnError>> + Send {
        async {
            Err(TurnError::message(
                "Distributed tasks are turned off (Settings → Devices).",
            ))
        }
    }
    fn batch_completion(
        &self,
        _project: &Path,
        _request: Value,
    ) -> impl Future<Output = Result<BatchCompletion, TurnError>> + Send {
        async {
            Err(TurnError::message(
                "Distributed tasks are turned off (Settings → Devices).",
            ))
        }
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Scope {
    Read,
    Write,
}

struct Grant {
    target: PathBuf,
    scope: Scope,
    directory: bool,
}

struct Change {
    path: PathBuf,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
}

pub struct ToolWorkspace {
    granted_root: bool,
    root: PathBuf,
    project: PathBuf,
    profile: PathBuf,
    cap: Workspace,
    profile_dir: Directory,
    checkpoints: OnceLock<Directory>,
    settings: Value,
    grants: Vec<Grant>,
    read_hashes: HashMap<PathBuf, String>,
}

fn denied() -> Value {
    json!({"denied":true,"message":DENIED})
}
fn invalid_path() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Путь находится вне рабочей папки лаборатории",
    )
}
fn cancelled(host: &impl ToolHost) -> Result<(), TurnError> {
    if host.cancelled() {
        Err(TurnError::model("MODEL_CANCELLED", "Действие остановлено"))
    } else {
        Ok(())
    }
}
fn display(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(tail) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{tail}");
        }
        if let Some(tail) = raw.strip_prefix(r"\\?\") {
            return tail.into();
        }
    }
    raw.into_owned()
}
fn relative(path: &Path, root: &Path) -> io::Result<PathBuf> {
    let path = path
        .strip_prefix(root)
        .map_err(|_| invalid_path())?
        .to_owned();
    if path
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        Ok(path)
    } else {
        Err(invalid_path())
    }
}
fn to_relative_wire(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

impl ToolWorkspace {
    pub fn new(
        workspace: &Path,
        profile: &Path,
        project: &Path,
        settings: Value,
    ) -> io::Result<Self> {
        let root = workspace.canonicalize()?;
        let project = project.canonicalize()?;
        let cap = Workspace::open(&root)?;
        Self::with_root(root, profile, project, settings, cap)
    }

    pub fn from_granted_root(
        root: PathBuf,
        profile: &Path,
        settings: Value,
        directory: Directory,
    ) -> io::Result<Self> {
        let mut workspace = Self::with_root(
            root.clone(),
            profile,
            root,
            settings,
            Workspace::from_directory(directory),
        )?;
        workspace.granted_root = true;
        Ok(workspace)
    }

    fn with_root(
        root: PathBuf,
        profile: &Path,
        project: PathBuf,
        settings: Value,
        cap: Workspace,
    ) -> io::Result<Self> {
        let profile = profile.canonicalize()?;
        relative(&project, &root)?;
        let profile_dir = Directory::open(&profile).map_err(io::Error::other)?;
        let checkpoints = match profile_dir.child("checkpoints", false) {
            Ok(directory) => OnceLock::from(directory),
            Err(error) if error.code == ErrorCode::NotFound => OnceLock::new(),
            Err(error) => return Err(io::Error::other(error)),
        };
        Ok(Self {
            granted_root: false,
            root,
            project,
            profile,
            cap,
            profile_dir,
            checkpoints,
            settings,
            grants: vec![],
            read_hashes: HashMap::new(),
        })
    }

    fn checkpoints(&self, create: bool) -> io::Result<Option<&Directory>> {
        if let Some(directory) = self.checkpoints.get() {
            return Ok(Some(directory));
        }
        // Read-only turns never need an undo directory. Before the first edit,
        // open and synchronize it through the same confined directory handle.
        match self.profile_dir.child("checkpoints", create) {
            Ok(directory) => {
                let _ = self.checkpoints.set(directory);
                Ok(self.checkpoints.get())
            }
            Err(error) if !create && error.code == ErrorCode::NotFound => Ok(None),
            Err(error) => Err(io::Error::other(error)),
        }
    }

    pub fn forget_read(&mut self, path: Option<&str>) {
        if let Some(path) = path {
            if let Ok(p) = self.resolve(path) {
                self.read_hashes.remove(&p);
            }
        } else {
            self.read_hashes.clear();
        }
    }

    pub async fn turn_checkpoint(
        &self,
        chat: &mut Value,
        user_id: &str,
        label: &str,
    ) -> io::Result<Value> {
        if !store::valid_id(user_id) {
            return Err(io::Error::other("Invalid checkpoint turn id"));
        }
        let user_index = rows(&chat["messages"])
            .iter()
            .position(|m| m["id"] == user_id && m["role"] == "user")
            .ok_or_else(|| io::Error::other("Checkpoint has no matching user turn"))?;
        let legacy = !rows(&chat["checkpoints"]).is_empty() && chat["legacyWorkspace"].is_null();
        let repo =
            git::Shadow::open(&self.profile, text(&chat["id"]), &self.project, legacy).await?;
        let label = prefix(label, 80);
        let commit = repo.snapshot(&format!("before: {label}")).await?;
        let point = json!({"id":user_id,"commit":commit,"time":now(),"label":label});
        chat["messages"][user_index]["checkpoint"] = json!(commit);
        workflow::append(chat, "checkpoints", point.clone(), 50);
        Ok(point)
    }

    pub async fn rewind(&mut self, chat: &mut Value, id: &str) -> io::Result<Value> {
        if !store::valid_id(id) {
            return Err(io::Error::other("Invalid checkpoint turn id"));
        }
        let point = rows(&chat["checkpoints"])
            .iter()
            .find(|p| p["id"] == id)
            .cloned()
            .ok_or_else(|| io::Error::other("Checkpoint not found"))?;
        if !rows(&chat["messages"])
            .iter()
            .any(|m| m["id"] == id && m["role"] == "user" && m["checkpoint"] == point["commit"])
        {
            return Err(io::Error::other(
                "Checkpoint does not match an owned user turn",
            ));
        }
        let point_time = point["time"]
            .as_u64()
            .ok_or_else(|| io::Error::other("Invalid checkpoint time"))?;
        let repo = git::Shadow::open(
            &self.profile,
            text(&chat["id"]),
            &self.project,
            chat["legacyWorkspace"].is_null(),
        )
        .await?;
        let restored = repo.restore(text(&point["commit"])).await?;
        if let Some(changes) = chat["workflow"]["changes"].as_array_mut() {
            for change in changes
                .iter_mut()
                .filter(|c| c["created"].as_u64().unwrap_or(0) >= point_time && c["undone"] != true)
            {
                change["undone"] = json!(true);
                change["rewound"] = json!(true);
            }
        }
        workflow::dirty(
            chat,
            &format!("Rewound to checkpoint: {}", text(&point["label"])),
        );
        self.save_workflow(chat)?;
        chat["taskEpoch"] = json!(chat["taskEpoch"].as_u64().unwrap_or(0).saturating_add(1));
        self.read_hashes.clear();
        Ok(restored)
    }

    /// Re-resolve a path using its nearest existing ancestor. Handle-relative
    /// I/O verifies directory and file type again at the time of use.
    fn resolve(&self, input: &str) -> io::Result<PathBuf> {
        if input.contains('\0') {
            return Err(invalid_path());
        }
        let supplied = Path::new(if input.is_empty() { "." } else { input });
        let path = if supplied.is_absolute() {
            supplied.to_owned()
        } else {
            self.project.join(supplied)
        };
        let mut normalized = PathBuf::new();
        for component in path.components() {
            match component {
                Component::ParentDir => {
                    if !normalized.pop() {
                        return Err(invalid_path());
                    }
                }
                Component::CurDir => {}
                _ => normalized.push(component),
            }
        }
        let mut probe = normalized.as_path();
        let mut suffix = vec![];
        let resolved = loop {
            match probe.canonicalize() {
                Ok(p) => break p,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if fs::symlink_metadata(probe).is_ok() {
                        return Err(invalid_path());
                    }
                    suffix.push(probe.file_name().ok_or_else(invalid_path)?);
                    probe = probe.parent().ok_or_else(invalid_path)?;
                }
                Err(e) => return Err(e),
            }
        };
        let target = suffix.into_iter().rev().fold(resolved, |p, n| p.join(n));
        relative(&target, &self.root)?;
        Ok(target)
    }

    async fn access(
        &mut self,
        host: &impl ToolHost,
        input: &str,
        scope: Scope,
        directory: bool,
        reason: &str,
    ) -> Result<Option<PathBuf>, TurnError> {
        cancelled(host)?;
        let target = self.resolve(input)?;
        if target.starts_with(&self.project)
            || self.grants.iter().any(|g| {
                (g.scope == Scope::Write || scope == Scope::Read)
                    && (target == g.target || g.directory && target.starts_with(&g.target))
            })
        {
            return Ok(Some(target));
        }
        let mode = if scope == Scope::Read {
            "read"
        } else {
            "write"
        };
        let response=host.approve("request_access",json!({"path":display(&target),"mode":mode,"kind":if directory{"directory"}else{"file"},
            "reason":reason,"duration":"До завершения текущей задачи"})).await?;
        cancelled(host)?;
        if response == Approval::Denied {
            return Ok(None);
        }
        if self.resolve(input)? != target {
            return Err(TurnError::message(
                "Путь изменился во время подтверждения. Запросите доступ заново.",
            ));
        }
        self.grants.push(Grant {
            target: target.clone(),
            scope,
            directory,
        });
        Ok(Some(target))
    }

    fn mode(&self) -> &str {
        self.settings["approvalMode"].as_str().unwrap_or("ask")
    }
    fn rules(&self) -> &[Value] {
        rows(&self.settings["allowRules"][display(&self.project)])
    }

    fn load(&self, path: &Path, max: u64) -> io::Result<Option<Vec<u8>>> {
        let name = relative(path, &self.root)?;
        // Check each component through the same Directory capability semantics
        // before an expected-missing parent is treated as a missing file.
        let mut owned = None;
        for part in name.parent().unwrap_or(Path::new("")).components() {
            let key = part.as_os_str().to_str().ok_or_else(invalid_path)?;
            let found = owned.as_ref().unwrap_or(self.cap.root()).child(key, false);
            match found {
                Ok(child) => owned = Some(child),
                Err(error) if error.code == kvalah_core::ErrorCode::NotFound => return Ok(None),
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        let basename = name
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid_path)?;
        owned
            .as_ref()
            .unwrap_or(self.cap.root())
            .read(basename, max)
            .map_err(io::Error::other)
    }

    fn present(&self, path: &Path, max: u64) -> io::Result<Vec<u8>> {
        self.load(path, max)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "File not found"))
    }

    fn inspection_root(&self, chat: &Value) -> PathBuf {
        if chat["project"]["existing"] == true {
            chat["project"]["rulesRoot"]
                .as_str()
                .and_then(|p| self.resolve(p).ok())
                .filter(|p| self.project.starts_with(p))
                .unwrap_or_else(|| self.project.clone())
        } else {
            self.root.clone()
        }
    }

    fn collect_rules(&self, chat: &Value, target: &Path) -> io::Result<Vec<Value>> {
        let base = self.inspection_root(chat);
        if !target.starts_with(&base) {
            return Ok(vec![]);
        }
        let mut ancestors: Vec<&Path> = target
            .ancestors()
            .take_while(|p| p.starts_with(&base))
            .collect();
        ancestors.reverse();
        let mut rules = vec![];
        for dir in ancestors {
            for name in ["AGENTS.md", "AGENTS.override.md"] {
                let path = dir.join(name);
                if let Some(raw) = self.load(&path, 256_000)? {
                    let content = String::from_utf8_lossy(&raw);
                    rules.push(json!({"path":display(&path),"hash":digest(content.as_bytes()),"content":content}));
                }
            }
        }
        Ok(rules)
    }

    fn new_rules(&self, chat: &Value, file: &Path) -> io::Result<Option<Value>> {
        let dir = file.parent().ok_or_else(invalid_path)?;
        let rules = self.collect_rules(chat, dir)?;
        if rules
            .iter()
            .any(|r| chat["workflow"]["seenRules"][text(&r["path"])] != r["hash"])
        {
            return Ok(Some(
                json!({"error":"New or changed instructions apply. Call inspect_project for this directory before editing.","directory":display(dir),"rules":rules}),
            ));
        }
        Ok(None)
    }

    fn inspect(&self, chat: &mut Value, start: &Path, git: Value) -> io::Result<Value> {
        static CONFIG: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^(README(?:\.[\w-]+)?|package\.json|pyproject\.toml|requirements\.txt|Cargo\.toml|go\.mod|.*\.csproj|.*\.sln|CMakeLists\.txt|Makefile|tsconfig\.json)$").unwrap()
        });
        let branch = Workspace::open(&self.project)?;
        let walk = search::walk(&branch, &relative(start, &self.project)?, 180, 3, true)?;
        let mut files = vec![];
        let mut configs = vec![];
        for f in walk.files {
            let local = Path::new(&f.path);
            let wire = local.components().collect::<PathBuf>();
            if !f.directory
                && configs.len() < 8
                && local
                    .file_name()
                    .and_then(|x| x.to_str())
                    .is_some_and(|n| CONFIG.is_match(n))
                && let Ok(Some(content)) = branch.read_bytes(local, 99_999)
            {
                configs.push(json!({"path":display(&wire),"content":prefix(&String::from_utf8_lossy(&content),16000)}));
            }
            files.push(
                json!({"path":display(&wire),"type":if f.directory{"directory"}else{"file"}}),
            );
        }
        let rules = self.collect_rules(chat, start)?;
        let w = &mut chat["workflow"];
        if !w["seenRules"].is_object() {
            w["seenRules"] = json!({});
        }
        for r in &rules {
            w["seenRules"][text(&r["path"])] = r["hash"].clone();
        }
        let mut git_summary = json!({"repository":git["repository"]});
        if let Some(branch) = git.get("branch") {
            git_summary["branch"] = branch.clone();
        }
        if let Some(changes) = git["changes"].as_array() {
            git_summary["changes"] = json!(changes.len());
        }
        w["inspection"] = json!({"at":now(),"tree":&files[..files.len().min(60)],"configFiles":configs.iter().map(|r|r["path"].clone()).collect::<Vec<_>>(),"rules":rules,"git":git_summary});
        Ok(
            json!({"root":display(&self.project),"files":files,"truncated":walk.truncated,"configs":configs,"rules":rules,"git":git}),
        )
    }

    pub fn prepare(&mut self, chat: &mut Value, goal: &str, id: &str) -> io::Result<()> {
        workflow::task_for(chat, goal, id);
        self.claim_workflow_reports(chat)?;
        if chat["workflow"]["inspection"].is_null() {
            self.inspect(chat, &self.project, json!({"repository":false}))?;
        }
        self.save_workflow(chat)
    }

    pub fn save_workflow(&self, chat: &mut Value) -> io::Result<()> {
        self.write_workflow_reports(chat, None)
    }

    pub fn recover_workflow_reports(
        &self,
        chat: &mut Value,
        legacy_unique: bool,
    ) -> io::Result<()> {
        self.write_workflow_reports(chat, Some(legacy_unique))
    }

    pub fn claim_workflow_reports(&self, chat: &mut Value) -> io::Result<()> {
        let book = self.report_book()?;
        let _lock = lock_reports(&book)?;
        let current = ReportOwner::load(&book)?;
        if let Some(owner) = current.as_ref()
            && owner.matches(chat)
        {
            return Ok(());
        }
        ReportOwner::claim(&book, chat, current.as_ref())
    }

    fn report_book(&self) -> io::Result<Directory> {
        let owners = self
            .profile_dir
            .child("workflow-report-authority", true)
            .map_err(io::Error::other)?;
        owners
            .child(&digest(display(&self.project).as_bytes()), true)
            .map_err(io::Error::other)
    }

    fn write_workflow_reports(&self, chat: &mut Value, recovery: Option<bool>) -> io::Result<()> {
        if !chat["workflow"].is_object() {
            return Ok(());
        }
        let book = self.report_book()?;
        let _lock = lock_reports(&book)?;
        if let Some(owner) = ReportOwner::load(&book)? {
            if recovery == Some(true)
                && chat["workflow"]["terminalReportPending"] == true
                && chat["workflow"]["reportGeneration"].is_null()
                && !owner.workflow.is_empty()
                && owner.same_workflow(chat)
            {
                // Authority may have survived a failed report write or chat save.
                // Reattach the exact workflow without allocating a new generation.
                chat["workflow"]["reportGeneration"] = json!(owner.generation);
            } else if !owner.matches(chat) {
                let workflow = chat["workflow"].as_object_mut().expect("workflow");
                workflow.remove("terminalReportPending");
                workflow.insert("reportAuthority".into(), json!("superseded"));
                return Ok(());
            }
        } else if let Some(unique) = recovery {
            if !unique || !chat["workflow"]["reportGeneration"].is_null() {
                chat["workflow"]["reportAuthority"] = json!("legacy_ambiguous");
                return Ok(());
            }
            ReportOwner::claim(&book, chat, None)?;
        }
        let rendered = workflow::render(chat);
        let existing = chat["project"]["existing"] == true;
        let w = &mut chat["workflow"];
        if !w["managedFiles"].is_object() {
            w["managedFiles"] = json!({});
        }
        let mut pending = Vec::with_capacity(2);
        for (name, body) in rendered {
            if w["managedFiles"][name].is_null() {
                let direct = self.project.join(name);
                let choice = if existing || self.load(&direct, MAX_EDIT)?.is_some() {
                    format!(".kvalah/{name}")
                } else {
                    name.into()
                };
                w["managedFiles"][name] = json!(choice);
            }
            let path = self.resolve(text(&w["managedFiles"][name]))?;
            if !path.starts_with(&self.project)
                || path.file_name().and_then(|s| s.to_str()) != Some(name)
            {
                return Err(invalid_path());
            }
            let before = self.load(&path, MAX_EDIT)?;
            if before.as_deref() != Some(body.as_bytes()) {
                pending.push((relative(&path, &self.root)?, before, body));
            }
        }
        if let [(left, None, left_body), (right, None, right_body)] = pending.as_slice()
            && left.parent() == right.parent()
        {
            self.cap
                .create_reports((left, left_body.as_bytes()), (right, right_body.as_bytes()))?;
        } else {
            for (path, before, body) in pending {
                self.cap.change_bytes(
                    &path,
                    before.as_deref().map(digest).as_deref(),
                    Some(body.as_bytes()),
                )?;
            }
        }
        if let Some(workflow) = w.as_object_mut() {
            workflow.remove("managedReportPending");
            workflow.remove("terminalReportPending");
            workflow.remove("reportAuthority");
        }
        Ok(())
    }

    fn read(&mut self, file: &Path, args: &Value) -> io::Result<Value> {
        let raw = self.present(file, 2_000_000)?;
        let decoded = patch::decode(&raw);
        if !decoded.utf8 && raw[..raw.len().min(8000)].contains(&0) {
            return Err(io::Error::other("Бинарный файл, чтение текста невозможно"));
        }
        let lines: Vec<_> = decoded.text.split('\n').collect();
        let start = args["startLine"]
            .as_u64()
            .unwrap_or(1)
            .clamp(1, lines.len() as u64) as usize;
        let requested = args["endLine"]
            .as_u64()
            .unwrap_or(start as u64 + 399)
            .min(lines.len() as u64) as usize;
        let mut end = requested.max(start);
        let mut content = lines[start - 1..end].join("\n");
        let max = self.settings["context"]
            .as_u64()
            .map(|c| {
                ((c as usize).saturating_sub(crate::context::predict_tokens(c as usize)) * 84 / 100)
                    .clamp(4000, 60_000)
            })
            .unwrap_or(12_000);
        while end > start && json!(content).to_string().len() > max {
            end = start + (end - start) * 4 / 5;
            content = lines[start - 1..end].join("\n");
        }
        let cropped = json!(content).to_string().len() > max;
        if cropped {
            content = prefix(&content, max / 3).into();
        }
        let complete = !cropped && start == 1 && end >= lines.len();
        let hash = digest(&raw);
        if complete {
            self.read_hashes.insert(file.to_owned(), hash.clone());
        } else {
            self.read_hashes.remove(file);
        }
        let mut result = json!({"path":display(file),"hash":hash,"totalLines":lines.len(),"startLine":start,"endLine":end,"truncated":!complete,
            "eol":if decoded.crlf{"CRLF"}else{"LF"},"content":content});
        if !decoded.utf8 {
            result["encoding"] = json!("not UTF-8: edits are refused");
        }
        if end < lines.len() {
            result["notice"] = json!(format!(
                "Показаны строки {start}–{end} из {}. Продолжи: read_file со startLine={}.",
                lines.len(),
                end + 1
            ));
        }
        Ok(result)
    }

    fn checkpoint(&self, change: &Change, id: &str) -> io::Result<()> {
        if !store::valid_id(id) {
            return Err(io::Error::other("invalid checkpoint id"));
        }
        let before = change
            .before
            .as_ref()
            .map(|raw| String::from_utf8_lossy(raw));
        let after_hash = change.after.as_deref().map(digest);
        let mut record = json!({"id":id,"file":display(&change.path),"before":before,"deleted":change.after.is_none(),"afterHash":after_hash,"created":now()});
        if let Some(bytes) = change
            .before
            .as_ref()
            .filter(|raw| !patch::decode(raw).utf8)
        {
            record["beforeBase64"] = json!(STANDARD.encode(bytes));
        }
        self.checkpoints(true)?
            .ok_or_else(|| io::Error::other("Checkpoint directory missing"))?
            .create(&format!("{id}.json"), &serde_json::to_vec(&record)?)
            .map_err(io::Error::other)
    }

    fn change(&mut self, chat: &mut Value, change: Change, id: &str) -> io::Result<Value> {
        workflow::assert_ready(chat)?;
        let path = display(&change.path);
        let hash = change.after.as_deref().map(digest);
        if change.before == change.after {
            return Ok(json!({"saved":path,"unchanged":true,"hash":hash}));
        }
        self.checkpoint(&change, id)?;
        self.cap.change_bytes(
            &relative(&change.path, &self.root)?,
            change.before.as_deref().map(digest).as_deref(),
            change.after.as_deref(),
        )?;
        self.read_hashes.remove(&change.path);
        let deleting = change.after.is_none();
        let note = if deleting {
            "File deleted: "
        } else {
            "File changed: "
        };
        workflow::dirty(chat, &format!("{note}{path}"));
        let label = relative(&change.path, &self.project)
            .map(|r| to_relative_wire(&r))
            .unwrap_or_else(|_| {
                change
                    .path
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        let left = change.before.as_deref().map(String::from_utf8_lossy);
        let right = change.after.as_deref().map(String::from_utf8_lossy);
        let diff = patch::unified_diff(left.as_deref(), right.as_deref(), &label);
        let (added, removed) = patch::diff_stats(&diff);
        workflow::append(
            &mut chat["workflow"],
            "changes",
            json!({"id":id,"path":path,"created":now(),"hash":hash,"deleted":deleting,
            "diff":diff,"stats":{"added":added,"removed":removed}}),
            200,
        );
        self.save_workflow(chat)?;
        let mut result = json!({"saved":path,"bytes":change.after.as_ref().map(Vec::len).unwrap_or(0),"hash":hash,"changeId":id,"diff":diff,"added":added,"removed":removed});
        if deleting {
            result["deleted"] = json!(true);
        }
        Ok(result)
    }

    fn write(
        &mut self,
        chat: &mut Value,
        file: PathBuf,
        name: &str,
        args: &Value,
        id: &str,
    ) -> io::Result<Value> {
        workflow::assert_ready(chat)?;
        let before = self.load(&file, MAX_EDIT)?;
        let input = text(&args["content"]);
        let existing = before.as_deref().map(patch::decode);
        if existing.as_ref().is_some_and(|decoded| !decoded.utf8) {
            return Err(io::Error::other(format!(
                "File is not valid UTF-8: {}. Refusing to edit it to avoid corruption.",
                display(&file)
            )));
        }
        let before_hash = before.as_deref().map(digest);
        let expected = args["expectedHash"].as_str().or_else(|| {
            (name == "write_file")
                .then(|| self.read_hashes.get(&file).map(String::as_str))
                .flatten()
        });
        if name == "write_file" && before.is_some() && expected.is_none() {
            return Err(io::Error::other(
                "Read the full file before replacing it, or use edit_file/apply_patch for exact fragments.",
            ));
        }
        if expected.is_some() && before_hash.as_deref() != expected {
            return Err(io::Error::other(
                "File changed since it was read. Read it again before editing.",
            ));
        }
        let bom = existing.as_ref().is_some_and(|s| s.bom);
        let crlf = existing
            .as_ref()
            .map(|s| s.crlf)
            .unwrap_or_else(|| input.contains("\r\n"));
        let mut edit_details = None;
        let draft = match name {
            "edit_file" => {
                let old = existing
                    .as_ref()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "File not found"))?;
                let edited = patch::replace_fragment(
                    &old.text,
                    text(&args["old_text"]),
                    text(&args["new_text"]),
                    args["replace_all"] == true,
                )?;
                edit_details = Some((edited.count, edited.strategy));
                edited.content
            }
            "append_file" => {
                let old = existing.as_ref().map(|t| t.text.as_str()).unwrap_or("");
                let next = patch::to_lf(input);
                format!(
                    "{old}{}{next}",
                    if !old.is_empty() && !old.ends_with('\n') && !next.starts_with('\n') {
                        "\n"
                    } else {
                        ""
                    }
                )
            }
            _ => patch::to_lf(input),
        };
        let after = patch::encode(&draft, bom, crlf);
        let mut result = self.change(
            chat,
            Change {
                path: file,
                before,
                after: Some(after),
            },
            id,
        )?;
        if let Some((n, strategy)) = edit_details {
            result["replacements"] = json!(n);
            result["match"] = json!(strategy);
        }
        if name == "append_file" {
            result.as_object_mut().expect("object").remove("diff");
            result["appended"] = json!(input.len());
            result["totalLines"] = json!(draft.split('\n').count());
        }
        Ok(result)
    }

    pub fn undo(&mut self, chat: &mut Value, id: &str) -> io::Result<Value> {
        if !store::valid_id(id) {
            return Err(io::Error::other("Change not found."));
        }
        let index = rows(&chat["workflow"]["changes"])
            .iter()
            .position(|v| v["id"] == id && v["undone"] != true)
            .ok_or_else(|| io::Error::other("Change not found."))?;
        let payload = self
            .checkpoints(false)?
            .ok_or_else(|| io::Error::other("Checkpoint not found."))?
            .read(&format!("{id}.json"), 32 << 20)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("Checkpoint not found."))?;
        let snapshot: Value = serde_json::from_slice(&payload)?;
        if snapshot["id"] != id || snapshot["file"] != chat["workflow"]["changes"][index]["path"] {
            return Err(io::Error::other(
                "Checkpoint ownership does not match the chat change.",
            ));
        }
        let original = text(&snapshot["file"]);
        let file = self.resolve(original)?;
        if display(&file) != original {
            return Err(io::Error::other("Path changed, automatic undo refused."));
        }
        // REST undo may only restore the actor's own recorded project mutations.
        if !file.starts_with(&self.project) {
            return Err(invalid_path());
        }
        let after = self.load(&file, MAX_EDIT)?;
        let expected = snapshot["afterHash"].as_str();
        if after.as_deref().map(digest).as_deref() != expected {
            return Err(io::Error::other(
                "File was modified after this change. Undo refused to preserve newer work.",
            ));
        }
        let before = if let Some(base64) = snapshot["beforeBase64"].as_str() {
            Some(STANDARD.decode(base64).map_err(io::Error::other)?)
        } else {
            snapshot["before"].as_str().map(|s| s.as_bytes().to_vec())
        };
        self.cap
            .change_bytes(&relative(&file, &self.root)?, expected, before.as_deref())
            .map_err(|e| io::Error::other(format!("restore file: {e}")))?;
        chat["workflow"]["changes"][index]["undone"] = json!(true);
        workflow::dirty(chat, &format!("Restored file: {original}"));
        // A derived status file may be held open after the requested content
        // was restored. Let Desktop persist the completed undo and regenerate
        // the report during normal workflow preparation.
        let mut result = json!({"restored":original});
        if self.save_workflow(chat).is_err() {
            chat["workflow"]["managedReportPending"] = json!(true);
            result["workflowReportPending"] = json!(true);
        }
        Ok(result)
    }

    async fn apply(
        &mut self,
        host: &impl ToolHost,
        chat: &mut Value,
        input: &str,
        reason: &str,
    ) -> Result<Value, TurnError> {
        workflow::assert_ready(chat)?;
        let mut plan = vec![];
        let mut used = HashSet::new();
        for operation in patch::parse(input)? {
            let Some(file) = self
                .access(host, operation.path(), Scope::Write, false, reason)
                .await?
            else {
                return Ok(denied());
            };
            if !used.insert(file.clone()) {
                return Err(TurnError::message(
                    "Patch lists the same destination twice.",
                ));
            }
            if let Some(blocked) = self.new_rules(chat, &file)? {
                return Ok(blocked);
            }
            let before = self.load(&file, MAX_EDIT)?;
            match operation {
                patch::Operation::Add { lines, .. } => {
                    if before.is_some() {
                        return Err(TurnError::message(
                            "Add File: file already exists. Use Update File.",
                        ));
                    }
                    plan.push(Change {
                        path: file,
                        before,
                        after: Some((lines.join("\n") + "\n").into_bytes()),
                    });
                }
                patch::Operation::Delete { .. } => {
                    if before.is_none() {
                        return Err(TurnError::message("Delete File: file not found."));
                    }
                    plan.push(Change {
                        path: file,
                        before,
                        after: None,
                    });
                }
                patch::Operation::Update { move_to, hunks, .. } => {
                    let old = patch::decode(
                        before
                            .as_deref()
                            .ok_or_else(|| TurnError::message("Update File: file not found."))?,
                    );
                    if !old.utf8 {
                        return Err(TurnError::message(
                            "File is not valid UTF-8. Refusing to edit it to avoid corruption.",
                        ));
                    }
                    let next = patch::apply_hunks(&old.text, &hunks, &display(&file))?;
                    let after = Some(patch::encode(&next, old.bom, old.crlf));
                    if let Some(target) = move_to {
                        let Some(dest) = self
                            .access(host, &target, Scope::Write, false, reason)
                            .await?
                        else {
                            return Ok(denied());
                        };
                        if dest != file {
                            if !used.insert(dest.clone()) || self.load(&dest, MAX_EDIT)?.is_some() {
                                return Err(TurnError::message("Move to: target exists."));
                            }
                            if let Some(blocked) = self.new_rules(chat, &dest)? {
                                return Ok(blocked);
                            }
                            plan.push(Change {
                                path: dest,
                                before: None,
                                after,
                            });
                            plan.push(Change {
                                path: file,
                                before,
                                after: None,
                            });
                            continue;
                        }
                    }
                    plan.push(Change {
                        path: file,
                        before,
                        after,
                    });
                }
            }
        }
        let mut applied = vec![];
        for change in plan {
            cancelled(host)?;
            let path = display(&change.path);
            let result = self.change(chat, change, &host.next_id())?;
            let mut row = json!({"path":path});
            for key in [
                "deleted",
                "unchanged",
                "changeId",
                "added",
                "removed",
                "diff",
            ] {
                if let Some(v) = result.get(key) {
                    row[key] = v.clone();
                }
            }
            applied.push(row);
        }
        Ok(json!({"applied":applied.len(),"files":applied}))
    }

    async fn shell(
        &mut self,
        host: &impl ToolHost,
        chat: &mut Value,
        args: &Value,
    ) -> Result<Value, TurnError> {
        let prepared = command::prepare(text(&args["command"]));
        let policy = command::policy(&prepared, self.mode(), self.rules());
        if !policy.read_only {
            workflow::assert_ready(chat)?;
        }
        let cwd_text = args["cwd"].as_str().unwrap_or(".");
        let Some(cwd) = self
            .access(
                host,
                cwd_text,
                Scope::Read,
                true,
                "Доступ необходим для запуска команды",
            )
            .await?
        else {
            return Ok(denied());
        };
        let timeout = args["timeoutSeconds"].as_u64().unwrap_or(300);
        if !policy.automatic {
            host.shell_phase("approval_dispatch", None);
            let answer=host.approve("run_shell",json!({"command":prepared,"cwd":display(&cwd),"timeoutSeconds":timeout,"reason":policy.reason,"rule":policy.suggested_rule})).await?;
            host.shell_phase("approval_returned", None);
            if answer == Approval::Denied {
                return Ok(denied());
            }
            if answer == Approval::Always
                && let Some(rule) = &policy.suggested_rule
            {
                host.store_approval_rule(&self.project, rule).await?;
                let rules = rules_mut(&mut self.settings, &display(&self.project));
                if !rules.iter().any(|v| v == rule) {
                    rules.push(json!(rule));
                    rules.drain(..rules.len().saturating_sub(50));
                }
            }
        }
        if self.resolve(cwd_text)? != cwd {
            return Err(TurnError::message(
                "Путь изменился во время подтверждения. Запросите доступ заново.",
            ));
        }
        if !policy.read_only {
            host.shell_phase("workflow_save", None);
            workflow::dirty(chat, &format!("Command started: {prepared}"));
            self.save_workflow(chat)?;
            host.shell_phase("workflow_saved", None);
        }
        let mut result = command::run(
            &prepared,
            &cwd,
            timeout,
            || host.cancelled(),
            |kind, s| host.terminal(kind, s),
            |phase, pid| host.shell_phase(phase, pid),
        )
        .await?;
        if policy.automatic {
            result["autoApproved"] = json!(policy.reason);
        }
        Ok(result)
    }

    fn source_snapshot(&self) -> io::Result<String> {
        const EXT: &[&str] = &[
            "exe", "dll", "pdb", "pak", "bin", "png", "jpg", "jpeg", "gif", "ico", "zip", "7z",
            "so", "dylib", "o", "obj", "class", "pyc",
        ];
        let scope = Workspace::open(&self.project)?;
        let scan = search::walk(&scope, Path::new(""), 5001, 40, false)?;
        if scan.truncated {
            return Err(io::Error::other(
                "Project exceeds the verification scan limit (5000 source files after .gitignore).",
            ));
        }
        let mut entries = vec![];
        for file in scan.files {
            if ["PLAN.md", "STATUS.md"].contains(&file.path.as_str())
                || Path::new(&file.path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| EXT.contains(&e.to_ascii_lowercase().as_str()))
            {
                continue;
            }
            if let Ok(Some(bytes)) = scope.read_bytes(Path::new(&file.path), 2_000_000) {
                entries.push([file.path, digest(&bytes)]);
            }
        }
        entries.sort_by(|left, right| {
            left[0]
                .to_lowercase()
                .cmp(&right[0].to_lowercase())
                .then_with(|| right[0].cmp(&left[0]))
        });
        Ok(digest(&serde_json::to_vec(&entries)?))
    }

    async fn verify(
        &mut self,
        host: &impl ToolHost,
        chat: &mut Value,
        args: &Value,
        reason: &str,
    ) -> Result<Value, TurnError> {
        workflow::assert_ready(chat)?;
        let script = command::prepare(text(&args["command"]));
        if command::read_only(&script) {
            return Err(TurnError::message(
                "A version/location check or read-only command is not a test or build.",
            ));
        }
        let result = self
            .shell(
                host,
                chat,
                &json!({"command":script,"cwd":display(&self.project),"timeoutSeconds":900}),
            )
            .await?;
        if result["denied"] == true {
            return Ok(result);
        }
        let mut artifacts = vec![];
        for artifact in rows(&args["artifacts"]) {
            let Some(path) = self
                .access(host, text(&artifact["path"]), Scope::Read, false, reason)
                .await?
            else {
                return Ok(denied());
            };
            let kind = text(&artifact["kind"]);
            let mut row = json!({"path":display(&path),"kind":kind});
            match self.present(&path, MAX_EDIT) {
                Ok(bytes) if !bytes.is_empty() && (kind != "exe" || bytes.starts_with(b"MZ")) => {
                    row["size"] = json!(bytes.len());
                    row["hash"] = json!(digest(&bytes));
                    row["exists"] = json!(true);
                }
                _ => {
                    row["exists"] = json!(false);
                    row["error"] = json!("File missing, empty, oversized or invalid executable");
                }
            }
            artifacts.push(row);
        }
        let mut launched = false;
        if let Some(launch) = args["launchArtifact"].as_str()
            && result["exitCode"] == 0
            && result["error"].is_null()
        {
            let Some(path) = self
                .access(host, launch, Scope::Read, false, reason)
                .await?
            else {
                return Ok(denied());
            };
            if !artifacts
                .iter()
                .any(|a| a["path"] == display(&path) && a["kind"] == "exe" && a["exists"] == true)
            {
                return Err(TurnError::message(
                    "launchArtifact must be a verified EXE from artifacts.",
                ));
            }
            if host.approve("run_shell",json!({"command":display(&path),"cwd":display(path.parent().ok_or_else(invalid_path)?),"reason":"Проверка запуска проверенного приложения","timeoutSeconds":3})).await?==Approval::Denied{return Ok(denied());}
            cancelled(host)?;
            if self.resolve(launch)? != path {
                return Err(TurnError::message("Путь изменился во время подтверждения."));
            }
            let expected = artifacts
                .iter()
                .find(|a| a["path"] == display(&path))
                .expect("verified artifact");
            if digest(&self.present(&path, MAX_EDIT)?) != text(&expected["hash"]) {
                return Err(TurnError::message("Artifact changed after verification."));
            }
            launched = command::launch(&path, || host.cancelled()).await?;
        }
        let passed = result["exitCode"] == 0
            && result["error"].is_null()
            && artifacts.iter().all(|a| a["exists"] == true)
            && (args["launchArtifact"].is_null() || launched);
        let evidence = json!({"id":host.next_id(),"command":script,"revision":chat["workflow"]["revision"],
            "passed":passed,"artifacts":artifacts,"launched":launched,"output":truncate_tail(text(&result["output"]),8000),
            "message":text(&result["error"]),"sourceHash":self.source_snapshot()?,"time":now()});
        let w = &mut chat["workflow"];
        workflow::append(w, "checks", evidence.clone(), 30);
        w["phase"] = json!(if passed { "verified" } else { "blocked" });
        self.save_workflow(chat)?;
        Ok(evidence)
    }

    fn finish(&self, chat: &mut Value, summary: &str) -> io::Result<Value> {
        let evidence = workflow::check_evidence(chat)?;
        let artifacts: Vec<_> = evidence
            .iter()
            .flat_map(|e| rows(&e["artifacts"]))
            .cloned()
            .collect();
        let contract = &chat["workflow"]["contract"];
        if contract["exe"] == true
            && !artifacts
                .iter()
                .any(|a| a["kind"] == "exe" && a["exists"] == true)
        {
            return Err(io::Error::other("The requested EXE was not verified."));
        }
        if contract["desktop"] == true {
            let desktop = self.root.join("Desktop");
            if !artifacts.iter().filter(|a| a["exists"] == true).any(|a| {
                self.resolve(text(&a["path"]))
                    .is_ok_and(|p| p.starts_with(&desktop))
            }) {
                return Err(io::Error::other(
                    "The requested desktop artifact was not verified at the desktop path.",
                ));
            }
        }
        if contract["exe"] == true && !evidence.iter().any(|e| e["launched"] == true) {
            return Err(io::Error::other("The EXE has not passed a launch check."));
        }
        for artifact in artifacts.iter().filter(|a| a["exists"] == true) {
            let file = self.resolve(text(&artifact["path"]))?;
            if digest(&self.present(&file, MAX_EDIT)?) != text(&artifact["hash"]) {
                return Err(io::Error::other(format!(
                    "Artifact changed after verification: {}",
                    display(&file)
                )));
            }
        }
        let last = evidence.last().expect("successful evidence is nonempty");
        if self.source_snapshot()? != text(&last["sourceHash"]) {
            return Err(io::Error::other(
                "Source changed after verification, run verify_project again.",
            ));
        }
        workflow::finish(chat, summary);
        Ok(
            json!({"completed":true,"summary":summary,"checks":evidence.iter().map(|e|e["command"].clone()).collect::<Vec<_>>(),"artifacts":artifacts}),
        )
    }

    async fn batch_edit(
        &mut self,
        host: &impl ToolHost,
        chat: &mut Value,
        args: &Value,
        reason: &str,
    ) -> Result<Value, TurnError> {
        static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)(\.\.\.|…)\s*(rest|remaining|existing|unchanged|other)\b|\b(rest of (the )?(file|code)|remains? unchanged|same as before|existing code here)\b").unwrap()
        });
        static EDIT: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?s)<updated_file>\n?(.*?)\n?</updated_file>").unwrap());
        static FENCED: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?s)```[\w.+-]*\n(.*?)\n```").unwrap());
        workflow::assert_ready(chat)?;
        let mut files: Vec<_> = rows(&args["files"])
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        if let Some(pattern) = args["pattern"].as_str().filter(|s| !s.trim().is_empty()) {
            let project = Workspace::open(&self.project)?;
            let found = search::find(&project, Path::new(""), pattern, 500)?;
            files.extend(
                rows(&found["files"])
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned),
            );
        }
        let mut seen = HashSet::new();
        files.retain(|p| seen.insert(p.clone()));
        files.truncate(300);
        if files.is_empty() {
            return Ok(json!({"error":"No files matched. Pass files or a glob pattern."}));
        }
        let context = self.settings["context"].as_u64().unwrap_or(16384);
        let max_chars = (context.saturating_sub(1024) * 12 / 10).clamp(4000, 60000) as usize;
        let instruction = prefix(text(&args["instruction"]), 4000);
        let mut queued = vec![];
        let mut skipped = vec![];
        for name in files {
            let Some(path) = self
                .access(host, &name, Scope::Write, false, reason)
                .await?
            else {
                return Ok(denied());
            };
            if let Some(blocked) = self.new_rules(chat, &path)? {
                return Ok(blocked);
            }
            let bytes = match self.present(&path, MAX_EDIT) {
                Ok(bytes) => bytes,
                Err(error) => {
                    skipped.push(json!({"path":name,"status":"error","reason":error.to_string()}));
                    continue;
                }
            };
            let decoded = patch::decode(&bytes);
            if !decoded.utf8 {
                skipped.push(
                    json!({"path":name,"status":"skipped","reason":"binary or invalid UTF-8 file"}),
                );
                continue;
            }
            let chars = decoded.text.encode_utf16().count();
            if chars > max_chars {
                skipped.push(json!({"path":name,"status":"skipped","reason":format!("too large for one request ({chars} chars, limit {max_chars})")}));
                continue;
            }
            let demand = (chars.saturating_mul(2).div_ceil(5) + 768).min(16384);
            let prompt = format!(
                "File: {name}\n<file>\n{}\n</file>\n\nInstruction: {instruction}\n\nApply the instruction to THIS file only. Reply with the COMPLETE updated file between <updated_file> and </updated_file> — every line, no placeholders. If no change is needed, reply exactly NO_CHANGE.",
                decoded.text
            );
            let model = chat["model"]
                .as_str()
                .or_else(|| self.settings["model"].as_str())
                .unwrap_or("");
            let request = json!({"model":model,"messages":[
                    {"role":"system","content":"You are a precise file-processing helper of kvalah. Work only on the file you are given."},
                    {"role":"user","content":prompt}
                ],"tools":[],"keepAlive":"10m","responseTimeoutMinutes":self.settings["modelResponseTimeoutMinutes"].as_u64().unwrap_or(10),
                "options":{"context":context,"maxTokens":demand,"temperature":0.1}});
            queued.push((name, path, bytes, decoded, request));
        }
        // The coordinator bounds independent provider requests, but applies
        // accepted file bytes strictly in the original order.
        let project = &self.project;
        let mut completed = stream::iter(queued.into_iter().enumerate().map(
            |(index, (name, path, bytes, decoded, request))| async move {
                let response = host.batch_completion(project, request).await;
                (index, name, path, bytes, decoded, response)
            },
        ))
        .buffer_unordered(4)
        .collect::<Vec<_>>()
        .await;
        completed.sort_by_key(|(index, _, _, _, _, _)| *index);
        let mut output = vec![];
        let mut tally = serde_json::Map::new();
        let mut changed = 0;
        for (_, name, path, original, decoded, replied) in completed {
            cancelled(host)?;
            let replied = match replied {
                Ok(response) => response,
                Err(error) => {
                    output.push(json!({"path":name,"status":"error","reason":error.message}));
                    continue;
                }
            };
            if !replied.device.is_empty() {
                let hits = tally.entry(replied.device).or_insert(json!(0));
                *hits = json!(hits.as_u64().unwrap_or(0) + 1);
            }
            if replied.reason == "length" {
                output.push(json!({"path":name,"status":"rejected","reason":"reply was cut off"}));
                continue;
            }
            let answer = replied.content.trim();
            let marker = answer.strip_prefix("NO_CHANGE").is_some_and(|s| {
                s.is_empty() || !s.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            });
            if marker {
                output.push(json!({"path":name,"status":"unchanged"}));
                continue;
            }
            let Some(block) = EDIT.captures(answer).or_else(|| FENCED.captures(answer)) else {
                output.push(json!({"path":name,"status":"rejected","reason":"no <updated_file> block in the reply"}));
                continue;
            };
            let mut replacement = patch::to_lf(&block[1]);
            if decoded.text.ends_with('\n') && !replacement.ends_with('\n') {
                replacement.push('\n');
            }
            if replacement == decoded.text {
                output.push(json!({"path":name,"status":"unchanged"}));
                continue;
            }
            if PLACEHOLDER.is_match(&replacement) && !PLACEHOLDER.is_match(&decoded.text) {
                output.push(json!({"path":name,"status":"rejected","reason":"the reply contains a placeholder instead of the full file"}));
                continue;
            }
            let (before_lines, after_lines) = (
                decoded.text.split('\n').count(),
                replacement.split('\n').count(),
            );
            if before_lines >= 20 && after_lines * 10 < before_lines * 6 {
                output.push(json!({"path":name,"status":"rejected","reason":format!("the reply dropped {} of {before_lines} lines",before_lines-after_lines)}));
                continue;
            }
            if self.resolve(&name)? != path {
                output.push(
                    json!({"path":name,"status":"error","reason":"Path changed after approval."}),
                );
                continue;
            }
            if let Some(blocked) = self.new_rules(chat, &path)? {
                output.push(json!({"path":name,"status":"error","reason":blocked["error"]}));
                continue;
            }
            let change = Change {
                path,
                before: Some(original),
                after: Some(patch::encode(&replacement, decoded.bom, decoded.crlf)),
            };
            match self.change(chat, change, &host.next_id()) {
                Ok(saved) => {
                    changed += 1;
                    output.push(json!({"path":name,"status":"changed","diff":prefix(text(&saved["diff"]),1500)}));
                }
                Err(error) => {
                    output.push(json!({"path":name,"status":"error","reason":error.to_string()}))
                }
            }
        }
        output.extend(skipped);
        Ok(
            json!({"mode":"edit","devices":tally,"files":output,"changed":changed,
            "note":if changed>0{"Files changed: run verify_project before finish_task."}else{"No file was changed."}}),
        )
    }

    pub async fn execute(
        &mut self,
        host: &impl ToolHost,
        call: &Value,
        chat: &mut Value,
    ) -> Result<Value, TurnError> {
        let function = &call["function"];
        let name = text(&function["name"]);
        let args = &function["arguments"];
        if self.granted_root {
            let current = Directory::open(&self.root).map_err(io::Error::other)?;
            if current.identity().map_err(io::Error::other)?
                != self.cap.root().identity().map_err(io::Error::other)?
            {
                return Err(TurnError::model(
                    "PROJECT_FOLDER_AUTHORITY",
                    "The selected project folder changed.",
                ));
            }
            if matches!(
                name,
                "run_shell"
                    | "verify_project"
                    | "git_status"
                    | "git_diff"
                    | "git_commit"
                    | "create_project"
                    | "parallel_tasks"
                    | "batch_files"
            ) {
                return Err(TurnError::model(
                    "PROJECT_FOLDER_TOOL_SCOPE",
                    "This tool requires a managed workspace. The selected folder permits file operations.",
                ));
            }
        }
        let fallback = format!("Доступ необходим для операции {name}");
        let reason = args["reason"].as_str().unwrap_or(&fallback);
        cancelled(host)?;
        match name {
            "batch_files" if args["mode"] == "edit" => {
                self.batch_edit(host, chat, args, reason).await
            }
            "parallel_tasks" | "batch_files" => host.distributed(call, &self.project).await,
            "inspect_project" => {
                let start = self.resolve(text(&args["path"]))?;
                let info = if self.granted_root {
                    json!({"repository":false})
                } else {
                    git::execute(
                        &self.root,
                        &relative(&self.project, &self.root)?,
                        git::Operation::Status,
                    )
                    .await
                    .unwrap_or(json!({"repository":false}))
                };
                Ok(self.inspect(chat, &start, info)?)
            }
            "update_plan" => {
                workflow::update_plan(chat, args)?;
                self.save_workflow(chat)?;
                Ok(chat["workflow"].clone())
            }
            "finish_task" => Ok(self.finish(chat, text(&args["summary"]))?),
            "verify_project" => self.verify(host, chat, args, reason).await,
            "run_shell" => self.shell(host, chat, args).await,
            "git_status" | "git_diff" | "git_commit" => {
                let op = match name {
                    "git_status" => git::Operation::Status,
                    "git_diff" => git::Operation::Diff {
                        file: args["file"].as_str().map(str::to_owned),
                        staged: args["staged"] == true,
                        max_chars: 12000,
                    },
                    _ => {
                        if self.mode()!="full"&&host.approve("git_commit",json!({"message":args["message"],"files":rows(&args["files"]),"cwd":display(&self.project)})).await?==Approval::Denied{return Ok(denied());}
                        cancelled(host)?;
                        git::Operation::Commit {
                            message: text(&args["message"]).into(),
                            files: rows(&args["files"])
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect(),
                        }
                    }
                };
                Ok(git::execute(&self.root, &relative(&self.project, &self.root)?, op).await?)
            }
            "apply_patch" => self.apply(host, chat, text(&args["patch"]), reason).await,
            "create_project" => {
                let title = text(&args["name"]);
                let slug = title
                    .trim()
                    .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("-");
                let id = host.next_id();
                if !store::valid_id(&id) {
                    return Err(TurnError::message("invalid project id"));
                }
                let label = prefix(if slug.is_empty() { "project" } else { &slug }, 48);
                let project =
                    Path::new("projects").join(format!("project-{label}-{}", prefix(&id, 8)));
                self.cap.create_project(&project)?;
                self.project = self.root.join(project);
                self.grants.clear();
                self.read_hashes.clear();
                chat["project"] =
                    json!({"name":prefix(title,120),"path":display(&self.project),"created":now()});
                let goal = chat["workflow"]["goal"]
                    .as_str()
                    .unwrap_or(title)
                    .to_owned();
                chat.as_object_mut()
                    .expect("chat object")
                    .remove("workflow");
                self.prepare(chat, &goal, &id)?;
                Ok(json!({"created":true,"project":chat["project"]}))
            }
            "get_environment" => Ok(json!({
                "platform":if cfg!(windows){"win32"}else if cfg!(target_os="macos"){"darwin"}else{"linux"},"workspace":display(&self.project),
                "project":chat["project"],"desktop":display(&self.root.join("Desktop")),
                "documents":display(&self.root.join("Documents")),"downloads":display(&self.root.join("Downloads")),
                "home":display(&self.root),"shell":if cfg!(windows){"Windows PowerShell 5.1"}else{"/bin/sh"},
                "tools":crate::toolcalls::names(&crate::toolcalls::definitions(false)),"approvalMode":self.mode(),
                "allowRules":self.rules(),"permissions":"Folder access is requested automatically. Shell commands follow this project's approval mode.",
                "grants":self.grants.iter().map(|g|json!({"path":display(&g.target),"mode":if g.scope==Scope::Write{"write"}else{"read"},"kind":if g.directory{"directory"}else{"file"}})).collect::<Vec<_>>()
            })),
            "request_access" => {
                let scope = if args["mode"] == "write" {
                    Scope::Write
                } else {
                    Scope::Read
                };
                let Some(dir) = self
                    .access(host, text(&args["path"]), scope, true, reason)
                    .await?
                else {
                    return Ok(denied());
                };
                Ok(
                    json!({"granted":true,"path":display(&dir),"mode":args["mode"],"duration":"current task"}),
                )
            }
            "search_code" | "find_files" => {
                let Some(start) = self
                    .access(host, text(&args["path"]), Scope::Read, true, reason)
                    .await?
                else {
                    return Ok(denied());
                };
                let base = if start.starts_with(&self.project) {
                    &self.project
                } else {
                    &start
                };
                let scan = Workspace::open(base)?;
                let relative = relative(&start, base)?;
                if name == "find_files" {
                    return Ok(search::find(&scan, &relative, text(&args["pattern"]), 200)?);
                }
                Ok(search::search(
                    &scan,
                    &relative,
                    search::Query {
                        pattern: text(&args["pattern"]),
                        glob: text(&args["glob"]),
                        regex: args["regex"] == true,
                        case_sensitive: args["caseSensitive"] == true,
                        max_results: args["maxResults"].as_u64().unwrap_or(80) as usize,
                    },
                )?)
            }
            "list_files" | "read_file" | "outline_file" | "write_file" | "edit_file"
            | "append_file" => {
                let scope = if matches!(name, "write_file" | "edit_file" | "append_file") {
                    Scope::Write
                } else {
                    Scope::Read
                };
                let Some(file) = self
                    .access(
                        host,
                        text(&args["path"]),
                        scope,
                        name == "list_files",
                        reason,
                    )
                    .await?
                else {
                    return Ok(denied());
                };
                match name {
                    "list_files" => {
                        let mut result = self.cap.list(&relative(&file, &self.root)?)?;
                        result["path"] = json!(display(&file));
                        Ok(result)
                    }
                    "read_file" => Ok(self.read(&file, args)?),
                    "outline_file" => {
                        let bytes = self.present(&file, 2_000_000)?;
                        let contents = String::from_utf8_lossy(&bytes);
                        let mut outline = search::outline(&file, &contents, 300);
                        outline["path"] = json!(display(&file));
                        outline["totalLines"] = json!(contents.split('\n').count());
                        if outline["supported"] == false {
                            outline["notice"] = json!(
                                "Тип файла не поддерживается outline, используйте search_code или read_file."
                            );
                        }
                        Ok(outline)
                    }
                    _ => {
                        if let Some(blocked) = self.new_rules(chat, &file)? {
                            return Ok(blocked);
                        }
                        Ok(self.write(chat, file, name, args, &host.next_id())?)
                    }
                }
            }
            _ => Err(TurnError::message("Неизвестный инструмент")),
        }
    }
}

fn rules_mut<'a>(settings: &'a mut Value, project: &str) -> &'a mut Vec<Value> {
    if !settings["allowRules"].is_object() {
        settings["allowRules"] = json!({});
    }
    if !settings["allowRules"][project].is_array() {
        settings["allowRules"][project] = json!([]);
    }
    settings["allowRules"][project]
        .as_array_mut()
        .expect("array")
}

fn truncate_tail(s: &str, limit: usize) -> &str {
    s.char_indices()
        .rev()
        .nth(limit.saturating_sub(1))
        .map(|(at, _)| &s[at..])
        .unwrap_or(s)
}
