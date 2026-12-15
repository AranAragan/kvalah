//! Explicit handoff of a closed Node Compute worker to Native Storage.
use super::{CONFIG, Directory, Enrollment, Policy, Preferences, Sha256Digest, TransferIdentity};
use crate::profile_migration::require_closed_node;
use kvalah_core::{DeviceId, ErrorCode};
use kvalah_governor::Ledger;
use kvalah_protocol::hash::sha256;
use kvalah_security::{PublicIdentity, SecretStore};
use kvalah_storage::{Backend, Profile, ReadOnly, Storage, Store};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const FORMAT: &str = "kvalah-node-compute-profile/1";
const FENCE: &str = ".kvalah-node-workspace-fence.json";
const RETIRING: &str = "node-compute-retiring-v1.json";
const IMPORT: &str = "node-compute-origin-v1.json";
const HOST_WRITER: &str = ".kvalah-node-handoff.lock";
const TARGET: &str = "rust-storage";
const STEP_DB: &str = "fusion-step-outbox.sqlite";

fn fail(code: &'static str) -> io::Error {
    io::Error::other(code)
}

fn read(dir: &Directory, name: &str, max: u64) -> io::Result<Option<Vec<u8>>> {
    dir.read(name, max).map_err(io::Error::other)
}

fn required(dir: &Directory, name: &str, max: u64) -> io::Result<Vec<u8>> {
    read(dir, name, max)?.ok_or_else(|| fail("NODE_PROFILE_INCOMPLETE"))
}

pub(in crate::http) fn ensure_open(dir: &Directory) -> io::Result<()> {
    if read(dir, RETIRING, 4096)?.is_some() {
        return Err(fail("NODE_PROFILE_ROLLBACK_IN_PROGRESS"));
    }
    Ok(())
}

fn optional_dir(dir: &Directory, name: &str) -> io::Result<Option<Directory>> {
    match dir.child(name, false) {
        Ok(child) => Ok(Some(child)),
        Err(error) if error.code == ErrorCode::NotFound => Ok(None),
        Err(error) => Err(io::Error::other(error)),
    }
}

fn object(dir: &Directory, name: &str, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    match read(dir, name, 512 << 10)? {
        Some(existing) if existing == bytes => Ok(()),
        Some(_) => Err(fail("NODE_PROFILE_IMPORT_CONFLICT")),
        None => dir.create(name, &bytes).map_err(io::Error::other),
    }
}

#[derive(Deserialize)]
struct Identity {
    version: u8,
    sealed: bool,
    device_id: DeviceId,
    public_key: String,
}

#[derive(Deserialize)]
struct NodeState {
    schema: u8,
    link: NodeLink,
    policy: Value,
    #[serde(default)]
    manual_pause: bool,
    #[serde(default)]
    participation: bool,
    #[serde(default)]
    setup_requested: bool,
    #[serde(default)]
    consents: Vec<Value>,
}

#[derive(Deserialize)]
struct NodeLink {
    endpoint: String,
    fingerprint: String,
    project_id: String,
    coordinator_key: String,
    device_state: String,
}

struct Source {
    path: PathBuf,
    shell: Directory,
    data: Directory,
    compute: Directory,
}

impl Source {
    fn open(root: &Path) -> io::Result<Self> {
        if !root.is_absolute() {
            return Err(fail("NODE_DESKTOP_PROFILE_REQUIRED"));
        }
        let shell = Directory::open(root).map_err(io::Error::other)?;
        let path = root.canonicalize()?;
        super::registered::verify_directory(&path, &shell)?;
        let data = shell.child("data", false).map_err(io::Error::other)?;
        let compute = data.child("compute-v2", false).map_err(io::Error::other)?;
        Ok(Self {
            path,
            shell,
            data,
            compute,
        })
    }

    fn closed(&self) -> io::Result<()> {
        require_closed_node(&[&self.shell, &self.data, &self.compute])
    }

    fn inspect(&self) -> io::Result<Inspection> {
        self.closed()?;
        let state_bytes = required(&self.compute, "state.json", 512 << 10)?;
        let state: NodeState = serde_json::from_slice(&state_bytes)?;
        if state.schema != 1
            || !matches!(
                state.link.device_state.as_str(),
                "active" | "pending" | "revoked"
            )
            || state.setup_requested
        {
            return Err(fail("NODE_PROFILE_NOT_READY_FOR_HANDOFF"));
        }
        if state.consents.len() > 1024 {
            return Err(fail("NODE_PROFILE_CONSENT_HISTORY_TOO_LARGE"));
        }
        let identities = self
            .compute
            .child("identity", false)
            .map_err(io::Error::other)?;
        let key_bytes = zeroize::Zeroizing::new(required(&identities, "identity.json", 8192)?);
        let id: Identity = serde_json::from_slice(&key_bytes)?;
        if id.version != 1 || !id.sealed {
            return Err(fail("NODE_PROFILE_KEY_MUST_BE_OS_SEALED"));
        }
        let public = PublicIdentity::from_spki_b64(&id.public_key).map_err(io::Error::other)?;
        let key_digest = public.digest();
        let link = state.link;
        let endpoint = url::Url::parse(&link.endpoint).map_err(io::Error::other)?;
        if endpoint.scheme() != "https"
            || endpoint.path() != "/"
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || link.project_id.is_empty()
            || link.project_id.len() > 128
        {
            return Err(fail("NODE_PROFILE_AUTHORITY_INVALID"));
        }
        let pin = Sha256Digest::from_bytes(
            kvalah_transport::parse_certificate_pin(&link.fingerprint).map_err(io::Error::other)?,
        )
        .to_string();
        PublicIdentity::from_spki_b64(&link.coordinator_key).map_err(io::Error::other)?;
        let enrollment = Enrollment {
            origin: endpoint.as_str().trim_end_matches('/').into(),
            pin,
            device: id.device_id,
            key_digest,
            project: link.project_id,
            coordinator_key: link.coordinator_key,
        };
        let policy = policy(&state.policy)?;
        let outbox = self.outbox()?;
        let budget = optional_dir(&self.compute, "governor")?
            .map(|dir| read(&dir, "budget.json", 64 << 10))
            .transpose()?
            .flatten();
        let ledger: NodeBudget = budget
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()?
            .unwrap_or_default();
        ledger.validate()?;
        let state_hash = sha256(&state_bytes);
        let plan = sha256(&serde_json::to_vec(&(
            FORMAT,
            self.shell.identity().map_err(io::Error::other)?,
            self.compute.identity().map_err(io::Error::other)?,
            &enrollment,
            state_hash,
            sha256(&key_bytes),
            &policy,
            &outbox,
            budget.as_deref().map(sha256),
        ))?);
        Ok(Inspection {
            enrollment,
            public_key: public.spki_base64().map_err(io::Error::other)?,
            policy,
            paused: state.manual_pause,
            participation_was_enabled: state.participation,
            state_hash,
            outbox,
            ledger,
            plan,
            consent_records: state.consents.len(),
            revoked_records: state
                .consents
                .iter()
                .filter(|row| row["revoked_at"].is_number())
                .count(),
        })
    }

    fn outbox(&self) -> io::Result<Vec<(String, Sha256Digest)>> {
        let Some(worker) = optional_dir(&self.compute, "worker")? else {
            return Ok(Vec::new());
        };
        let mut verified = Vec::new();
        if let Some(outbox) = optional_dir(&worker, "outbox")? {
            for (key, kind) in outbox.entries_bounded(8192).map_err(io::Error::other)? {
                if kind != "directory" || key.len() != 64 || key.parse::<Sha256Digest>().is_err() {
                    return Err(fail("NODE_PROFILE_OUTBOX_UNKNOWN"));
                }
                let entry = outbox.child(&key, false).map_err(io::Error::other)?;
                let record = required(&entry, "meta.json", 1 << 20)?;
                let meta: Value = serde_json::from_slice(&record)?;
                if meta["key"] != key
                    || meta["payload_sha256"]
                        .as_str()
                        .is_none_or(|s| s.parse::<Sha256Digest>().is_err())
                    || !matches!(
                        meta["state"].as_str(),
                        Some(
                            "committed"
                                | "rejected"
                                | "abandoned"
                                | "expired"
                                | "quarantined"
                                | "corrupt"
                                | "cancelled"
                                | "COMPLETE"
                                | "CANCELLED"
                                | "EXPIRED"
                        )
                    )
                {
                    return Err(fail("NODE_PROFILE_OUTBOX_PENDING"));
                }
                verified.push((key, sha256(&record)));
            }
        }
        if let Some(db) = read(&worker, STEP_DB, 64 << 20)? {
            for suffix in ["-wal", "-journal"] {
                if read(&worker, &format!("{STEP_DB}{suffix}"), 1)?
                    .is_some_and(|bytes| !bytes.is_empty())
                {
                    return Err(fail("NODE_PROFILE_OUTBOX_PENDING"));
                }
            }
            let db_path = self.path.join("data/compute-v2/worker").join(STEP_DB);
            let owner = ReadOnly::open(&db_path).map_err(io::Error::other)?;
            let busy: bool = owner
                .connection()
                .query_row("SELECT EXISTS(SELECT 1 FROM steps)", [], |r| r.get(0))
                .map_err(|_| fail("NODE_PROFILE_OUTBOX_UNKNOWN"))?;
            if busy || read(&worker, STEP_DB, 64 << 20)?.as_deref() != Some(db.as_slice()) {
                return Err(fail("NODE_PROFILE_OUTBOX_PENDING"));
            }
            verified.push((STEP_DB.into(), sha256(&db)));
        }
        verified.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(verified)
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct NodeBudget {
    version: Option<u8>,
    days: std::collections::BTreeMap<String, NodeUsage>,
    max_day: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct NodeUsage {
    wall_ms: f64,
    gpu_ms: f64,
    cpu_ms: f64,
    bytes: u64,
}

impl NodeUsage {
    fn valid(&self) -> bool {
        [self.wall_ms, self.gpu_ms, self.cpu_ms]
            .into_iter()
            .all(|ms| (0.0..=9_007_199_254_740_991.0).contains(&ms))
            && self.bytes <= 9_007_199_254_740_991
    }
}

impl NodeBudget {
    fn validate(&self) -> io::Result<()> {
        if self.version.is_some_and(|n| n != 1)
            || self.days.len() > 40
            || !self.days.values().all(NodeUsage::valid)
            || self
                .max_day
                .as_ref()
                .is_some_and(|day| !self.days.contains_key(day))
            || self.days.keys().chain(self.max_day.iter()).any(|day| {
                day.len() != 10
                    || !day.bytes().enumerate().all(|(i, b)| {
                        if i == 4 || i == 7 {
                            b == b'-'
                        } else {
                            b.is_ascii_digit()
                        }
                    })
            })
        {
            return Err(fail("NODE_PROFILE_LEDGER_INVALID"));
        }
        Ok(())
    }
}

fn policy(legacy: &Value) -> io::Result<Policy> {
    let old = legacy
        .as_object()
        .ok_or_else(|| fail("NODE_PROFILE_POLICY_INVALID"))?;
    if old.get("policy_version") != Some(&json!(1)) {
        return Err(fail("NODE_PROFILE_POLICY_INVALID"));
    }
    let mut native = serde_json::to_value(Policy::default())?;
    for (name, value) in native.as_object_mut().expect("policy object") {
        if name != "quiet_hours"
            && let Some(previous) = old.get(name)
        {
            *value = previous.clone();
        }
    }
    match old.get("activity_mode").and_then(Value::as_str) {
        Some("strict") => native["strict_activity"] = json!(true),
        Some("cooperative") | None => (),
        _ => return Err(fail("NODE_PROFILE_POLICY_INVALID")),
    }
    if let Some(quiet) = old.get("quiet_hours") {
        match quiet["enabled"].as_bool() {
            Some(false) => native["quiet_hours"] = Value::Null,
            Some(true) => {
                let minute = |name: &str| -> io::Result<u16> {
                    let s = quiet[name]
                        .as_str()
                        .ok_or_else(|| fail("NODE_PROFILE_POLICY_INVALID"))?;
                    let (h, m) = s
                        .split_once(':')
                        .ok_or_else(|| fail("NODE_PROFILE_POLICY_INVALID"))?;
                    let h = h.parse::<u16>().ok().filter(|n| *n < 24);
                    let m = m.parse::<u16>().ok().filter(|n| *n < 60);
                    h.zip(m)
                        .map(|(h, m)| h * 60 + m)
                        .ok_or_else(|| fail("NODE_PROFILE_POLICY_INVALID"))
                };
                native["quiet_hours"] = json!([minute("from")?, minute("to")?]);
            }
            None => return Err(fail("NODE_PROFILE_POLICY_INVALID")),
        }
    }
    let policy: Policy = serde_json::from_value(native)?;
    policy.validate().map_err(io::Error::other)?;
    Ok(policy)
}

struct Inspection {
    enrollment: Enrollment,
    public_key: String,
    policy: Policy,
    paused: bool,
    participation_was_enabled: bool,
    state_hash: Sha256Digest,
    outbox: Vec<(String, Sha256Digest)>,
    ledger: NodeBudget,
    plan: Sha256Digest,
    consent_records: usize,
    revoked_records: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fence {
    format: String,
    plan: Sha256Digest,
    stage: Sha256Digest,
}

impl Fence {
    fn begin(source: &Source, plan: Sha256Digest) -> io::Result<(Self, bool)> {
        if let Some(record) = read(&source.compute, FENCE, 4096)? {
            let item: Self = serde_json::from_slice(&record)?;
            if item.format != FORMAT || item.plan != plan {
                return Err(fail("NODE_PROFILE_IMPORT_ALREADY_FENCED"));
            }
            return Ok((item, false));
        }
        if optional_dir(&source.shell, TARGET)?.is_some() {
            return Err(fail("NATIVE_WORKSPACE_DESTINATION_EXISTS"));
        }
        let item = Self {
            format: FORMAT.into(),
            plan,
            stage: Sha256Digest::from_bytes(super::super::random::<32>()?),
        };
        source
            .compute
            .create(FENCE, &serde_json::to_vec(&item)?)
            .map_err(io::Error::other)?;
        Ok((item, true))
    }

    fn stage_name(&self) -> String {
        format!(".kvalah-node-workspace-{}", self.stage)
    }
}

pub(super) fn assessment(path: &Path) -> Value {
    preview(path).unwrap_or_else(|error| {
        let code = error.to_string();
        let verified = matches!(
            code.as_str(),
            "SOURCE_REQUIRES_QUIESCENCE"
                | "NODE_DESKTOP_PROFILE_REQUIRED"
                | "NODE_PROFILE_INCOMPLETE"
                | "NODE_PROFILE_NOT_READY_FOR_HANDOFF"
                | "NODE_PROFILE_KEY_MUST_BE_OS_SEALED"
                | "NODE_PROFILE_OUTBOX_PENDING"
                | "NODE_PROFILE_OUTBOX_UNKNOWN"
                | "NODE_PROFILE_IMPORT_ALREADY_FENCED"
                | "NATIVE_WORKSPACE_DESTINATION_EXISTS"
        );
        json!({"blocker":if verified { code.as_str() } else { "NODE_PROFILE_UNAVAILABLE" }})
    })
}

fn preview(path: &Path) -> io::Result<Value> {
    let source = Source::open(path)?;
    let snapshot = source.inspect()?;
    let fence = read(&source.compute, FENCE, 4096)?
        .map(|bytes| serde_json::from_slice::<Fence>(&bytes))
        .transpose()?;
    if fence
        .as_ref()
        .is_some_and(|f| f.format != FORMAT || f.plan != snapshot.plan)
    {
        return Err(fail("NODE_PROFILE_IMPORT_ALREADY_FENCED"));
    }
    let target = optional_dir(&source.shell, TARGET)?;
    let phase = match (fence.as_ref(), target) {
        (Some(fence), Some(target)) => {
            let marker: Value = serde_json::from_slice(&required(&target, IMPORT, 512 << 10)?)?;
            if marker["format"] != FORMAT
                || marker["plan"] != json!(snapshot.plan)
                || marker["transaction"] != json!(fence.stage)
            {
                return Err(fail("NATIVE_WORKSPACE_DESTINATION_EXISTS"));
            }
            ensure_open(&target)?;
            "published"
        }
        (None, Some(_)) => return Err(fail("NATIVE_WORKSPACE_DESTINATION_EXISTS")),
        (Some(_), None) => "staged",
        (None, None) => "ready_for_bridge",
    };
    let link = &snapshot.enrollment;
    let daily_usage = snapshot
        .ledger
        .days
        .last_key_value()
        .map(|(day, usage)| json!({"day":day,"usage":usage}));
    Ok(json!({
        "format":FORMAT,"plan":snapshot.plan,"device":link.device,
        "endpoint":link.origin,"project":link.project,"pin":link.pin,"paused":snapshot.paused,
        "consent_records":snapshot.consent_records,"revoked_records":snapshot.revoked_records,
        "sealed":true,"native_storage_requires_consent":true,
        "node_participation":snapshot.participation_was_enabled,"policy":snapshot.policy,
        "recorded_usage":daily_usage,"closed_outbox_entries":snapshot.outbox.len(),
        "phase":phase,"source_path":path,
        "target_path":if phase == "published" { Some(path.join(TARGET)) } else { None },
    }))
}

pub(super) fn migration_boundary(dir: &Directory) -> io::Result<Option<Value>> {
    let import = read(dir, IMPORT, 512 << 10)?
        .map(|data| serde_json::from_slice::<Value>(&data))
        .transpose()?;
    Ok(import
        .filter(|entry| entry["format"] == FORMAT)
        .and_then(|entry| entry.get("coordinator_boundary").cloned()))
}

pub(in crate::http) fn announce(path: &Path) -> io::Result<()> {
    let plan = preview(path)?;
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &plan)?;
    writeln!(output)
}

pub(in crate::http) async fn import(root: &Path, approval: Sha256Digest) -> io::Result<()> {
    let frame = TransferIdentity::read_frame()?;
    let identity = TransferIdentity::from_frame(&frame, false)?;
    let source = Source::open(root)?;
    let lock = source
        .compute
        .lock_file(HOST_WRITER)
        .map_err(io::Error::other)?;
    lock.try_lock()
        .map_err(|_| fail("NODE_PROFILE_WRITER_BUSY"))?;
    let snapshot = source.inspect()?;
    if snapshot.plan != approval
        || identity.device != snapshot.enrollment.device
        || identity.keys.identity().digest() != snapshot.enrollment.key_digest
    {
        return Err(fail("NODE_PROFILE_APPROVAL_STALE_OR_KEY_MISMATCH"));
    }
    if let Some(target) = optional_dir(&source.shell, TARGET)? {
        let record = required(&target, IMPORT, 64 << 10)?;
        let value: Value = serde_json::from_slice(&record)?;
        let saved = read(&source.compute, FENCE, 4096)?
            .ok_or_else(|| fail("NATIVE_WORKSPACE_DESTINATION_EXISTS"))?;
        let fence: Fence = serde_json::from_slice(&saved)?;
        if fence.plan != approval
            || fence.format != FORMAT
            || value["plan"] != json!(approval)
            || value["transaction"] != json!(fence.stage)
        {
            return Err(fail("NATIVE_WORKSPACE_DESTINATION_EXISTS"));
        }
        super::registered::open(&target)?;
        return Ok(());
    }

    let (fence, new_fence) = Fence::begin(&source, approval)?;
    // A compatible Node host publishes its writer marker before opening the
    // profile. With the fence in place, the boundary proof and snapshot apply
    // to the same quiescent Node owner.
    let verified = async {
        if source.inspect()?.plan != approval {
            return Err(fail("NODE_PROFILE_APPROVAL_STALE"));
        }
        boundary(&snapshot.enrollment, &identity, approval).await
    }
    .await;
    let signed_boundary = match verified {
        Ok(boundary) => boundary,
        Err(error) => {
            // No destination or OS credential has been written by this first
            // attempt. An older interrupted transaction retains its fence.
            if new_fence {
                source.compute.remove(FENCE).map_err(io::Error::other)?;
            }
            return Err(error);
        }
    };
    let name = fence.stage_name();
    let stage_path = source.path.join(&name);
    let stage = source.shell.child(&name, true).map_err(io::Error::other)?;
    {
        let lock = stage
            .lock_file(".kvalah-desktop-writer")
            .map_err(io::Error::other)?;
        lock.try_lock()
            .map_err(|_| fail("NODE_PROFILE_WRITER_BUSY"))?;
        let worker = match optional_dir(&stage, super::WORKER_STORE)? {
            Some(_) => Profile::open(&stage_path.join(super::WORKER_STORE)),
            None => Profile::create(&stage_path.join(super::WORKER_STORE), Backend::Rust),
        }
        .map_err(io::Error::other)?;
        let worker_dir = stage
            .child(super::WORKER_STORE, false)
            .map_err(io::Error::other)?;
        object(&worker_dir, "worker-enrollment.json", &snapshot.enrollment)?;
        seed_budget(worker, &worker_dir, snapshot.ledger).await?;
        let credentials = stage.child("credentials", true).map_err(io::Error::other)?;
        object(
            &credentials,
            "identity.json",
            &json!({
                "version":1,"device_id":snapshot.enrollment.device,
                "public_key":snapshot.public_key,"sealed":true
            }),
        )?;
        stage.child("workspace", true).map_err(io::Error::other)?;
        let mut prefs = Preferences {
            enabled: true,
            policy: snapshot.policy,
            ..Preferences::default()
        };
        prefs.participation.link = Some(super::participation::Link::from(&snapshot.enrollment));
        prefs.participation.paused = snapshot.paused;
        // The Node consent remains in its source history. Storage is a new scope.
        object(&stage, CONFIG, &prefs)?;
        if read(&stage, IMPORT, 512 << 10)?.is_none() {
            object(
                &stage,
                IMPORT,
                &json!({
                    "format":FORMAT,"plan":approval,"transaction":fence.stage,"node_state_sha256":snapshot.state_hash,
                    "original_participation":snapshot.participation_was_enabled,"original_pause":snapshot.paused,
                    "consent_history_records":snapshot.consent_records,
                    "closed_outbox_entries":snapshot.outbox,"coordinator_boundary":signed_boundary,
                }),
            )?;
        }
    }
    super::registered::prepare_import(&stage_path, &stage, &frame)?;
    // Credential UI and disk writes can take longer than the original
    // observation. Recheck the authority before exposing the destination.
    boundary(&snapshot.enrollment, &identity, approval).await?;
    source.closed()?;
    let current = source.inspect()?;
    if current.plan != approval {
        return Err(fail("NODE_PROFILE_APPROVAL_STALE"));
    }
    drop(stage);
    source
        .shell
        .publish_directory(&name, TARGET)
        .map_err(io::Error::other)
}

async fn boundary(
    enrollment: &Enrollment,
    identity: &TransferIdentity,
    plan: Sha256Digest,
) -> io::Result<Value> {
    let stop = CancellationToken::new();
    tokio::time::timeout(
        Duration::from_secs(30),
        kvalah_worker::verify_profile_boundary(enrollment, identity.keys.clone(), plan, &stop),
    )
    .await
    .map_err(|_| fail("NODE_PROFILE_AUTHORITY_UNAVAILABLE"))?
    .map_err(io::Error::other)
}

pub(in crate::http) async fn rollback(root: &Path, approval: Sha256Digest) -> io::Result<()> {
    let identity = TransferIdentity::read_from_parent(false)?;
    let source = Source::open(root)?;
    let lock = source
        .compute
        .lock_file(HOST_WRITER)
        .map_err(io::Error::other)?;
    lock.try_lock()
        .map_err(|_| fail("NODE_PROFILE_WRITER_BUSY"))?;
    let snapshot = source.inspect()?;
    let fence: Fence = serde_json::from_slice(&required(&source.compute, FENCE, 4096)?)?;
    if fence.format != FORMAT
        || fence.plan != approval
        || snapshot.plan != approval
        || snapshot.enrollment.device != identity.device
        || identity.keys.identity().digest() != snapshot.enrollment.key_digest
    {
        return Err(fail("NODE_PROFILE_APPROVAL_STALE_OR_KEY_MISMATCH"));
    }
    boundary(&snapshot.enrollment, &identity, approval).await?;
    let retired = format!(".kvalah-node-workspace-rollback-{}", fence.stage);
    if let Some(target) = optional_dir(&source.shell, TARGET)? {
        let marker: Value = serde_json::from_slice(&required(&target, IMPORT, 512 << 10)?)?;
        if marker["transaction"] != json!(fence.stage) || marker["plan"] != json!(approval) {
            return Err(fail("NATIVE_WORKSPACE_DESTINATION_EXISTS"));
        }
        let writer = target
            .open_file(".kvalah-desktop-writer")
            .map_err(io::Error::other)?;
        writer
            .try_lock()
            .map_err(|_| fail("NODE_PROFILE_WRITER_BUSY"))?;
        let _resources = crate::ownership::lock_quiescent(&target)?;
        let worker = Profile::open(&source.path.join(TARGET).join(super::WORKER_STORE))
            .map_err(io::Error::other)?;
        let _worker = worker
            .writer(Backend::Rust)
            .map_err(|_| fail("PROFILE_WORKER_BUSY"))?;
        let prefs: Preferences = serde_json::from_slice(&required(&target, CONFIG, 512 << 10)?)?;
        // A begun native role has its own consent/quota history. Returning
        // the authority then requires reconciliation, not a local rollback.
        if prefs.participation.consent_view()["history"]
            .as_array()
            .is_none_or(|rows| !rows.is_empty())
        {
            return Err(fail("NODE_PROFILE_ROLLBACK_REQUIRES_RECONCILIATION"));
        }
        if optional_dir(&source.shell, &retired)?.is_some() {
            return Err(fail("NODE_PROFILE_ROLLBACK_DESTINATION_EXISTS"));
        }
        // Windows cannot rename a directory with these child handles open.
        // Persist the retirement under the existing writer before dropping any
        // handles. Every product reopen checks it under the same writer lock.
        object(
            &target,
            RETIRING,
            &json!({"format":FORMAT,"plan":approval,"transaction":fence.stage}),
        )?;
        drop(_worker);
        drop(_resources);
        drop(writer);
        drop(target);
        source
            .shell
            .publish_directory(TARGET, &retired)
            .map_err(io::Error::other)?;
    } else if optional_dir(&source.shell, &retired)?.is_none() {
        let staging = fence.stage_name();
        if optional_dir(&source.shell, &staging)?.is_some() {
            source
                .shell
                .publish_directory(&staging, &retired)
                .map_err(io::Error::other)?;
        }
    }
    // Retain every staged/retired file and its protected credential. Return
    // write ownership only after the native directory has been set aside.
    source.compute.remove(FENCE).map_err(io::Error::other)
}

async fn seed_budget(profile: Profile, directory: &Directory, old: NodeBudget) -> io::Result<()> {
    if read(directory, "worker-ledger.json", 4096)?.is_some() {
        return Ok(());
    }
    let store = Storage::open(profile, "node-profile-handoff", 8).map_err(io::Error::other)?;
    let at = super::clock();
    let (day, _) = kvalah_platform::calendar::local(at)
        .ok_or_else(|| io::Error::other("local calendar unavailable"))?;
    let ledger=store.transaction(Store::StoragePeer,move |tx|{
        // Node accounts by local calendar day. A UTC day can overlap two local
        // buckets. Charge every possibly overlapping bucket, including a future
        // maximum retained across a backwards clock, so handoff cannot refill it.
        let mut result=Ledger{day,..Ledger::default()};
        for (date,usage) in old.days {
            let old_day:Option<u32>=tx.query_row(
                "SELECT CAST(strftime('%s',?) AS INTEGER)/86400", [&date], |r|r.get(0))
                .map_err(kvalah_storage::sql_error)?;
            let Some(old_day)=old_day else {
                return Err(kvalah_core::KvalahError::new(ErrorCode::InvalidSchema,"invalid Node budget date"));
            };
            if old_day.saturating_add(1)>=day {
                result.day=result.day.max(old_day);
                result.wall_ms=result.wall_ms.saturating_add(usage.wall_ms.ceil() as u64);
                result.gpu_ms=result.gpu_ms.saturating_add(usage.gpu_ms.ceil() as u64);
                result.cpu_ms=result.cpu_ms.saturating_add(usage.cpu_ms.ceil() as u64);
                result.bytes=result.bytes.saturating_add(usage.bytes);
            }
        }
        tx.execute("INSERT INTO traffic(id,day,bytes) VALUES(1,date(?,'unixepoch'),?)
                   ON CONFLICT(id) DO UPDATE SET day=excluded.day,bytes=max(traffic.bytes,excluded.bytes)",
                   [u64::from(result.day)*86_400,result.bytes.min(i64::MAX as u64)])
            .map_err(kvalah_storage::sql_error)?;
        Ok(result)
    }).map_err(io::Error::other)?.resolve().await.map_err(io::Error::other)?;
    drop(store);
    object(directory, "worker-ledger.json", &ledger)
}
