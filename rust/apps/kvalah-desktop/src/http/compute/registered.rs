//! One-time, in-place handoff of the existing Native Storage owner.
use super::participation::{Link, worker_store};
use super::{CONFIG, Directory, Enrollment, Preferences, Sha256Digest, TransferIdentity};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use kvalah_platform::credentials;
use kvalah_security::{PublicIdentity, SecretStore};
use kvalah_storage::{Backend, Profile};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
};

const FORMAT: &str = "kvalah-workspace-owner/1";
const RECEIPT: &str = "workspace-owner-v1.json";
const PENDING: &str = "workspace-owner-pending-v1.json";
const PENDING_FORMAT: &str = "kvalah-workspace-owner-pending/1";
const WRITER: &str = ".kvalah-desktop-writer";
const RECEIPT_LIMIT: u64 = 16 << 10;

fn fail(code: &'static str) -> io::Error {
    io::Error::other(code)
}

fn digest(bytes: &[u8]) -> Sha256Digest {
    Sha256Digest::from_bytes(Sha256::digest(bytes).into())
}

pub(in crate::http) fn profile_path(selected: &Path) -> io::Result<PathBuf> {
    if !selected.is_absolute()
        || selected
            .file_name()
            .is_none_or(|name| name != "rust-storage")
    {
        return Err(fail("NATIVE_STORAGE_PROFILE_REQUIRED"));
    }
    let dir = Directory::open(selected).map_err(io::Error::other)?;
    let path = selected.canonicalize()?;
    verify_directory(&path, &dir)?;
    Ok(path)
}

pub(in crate::http) fn verify_directory(path: &Path, dir: &Directory) -> io::Result<()> {
    let current = Directory::open(path).map_err(io::Error::other)?;
    if current.identity().map_err(io::Error::other)? != dir.identity().map_err(io::Error::other)? {
        return Err(fail("PROFILE_LOCATION_CHANGED"));
    }
    Ok(())
}

#[derive(Deserialize)]
struct Identity {
    version: u8,
    device_id: kvalah_core::DeviceId,
    public_key: String,
    sealed: bool,
}

struct Binding {
    credentials: Directory,
    worker: String,
    enrollment: Enrollment,
    public: PublicIdentity,
    scope: Sha256Digest,
    plan: Sha256Digest,
    evaluation_consent: bool,
}

impl Binding {
    fn load(dir: &Directory, preview: bool) -> io::Result<Self> {
        super::node_profile::ensure_open(dir)?;
        let config = dir
            .read(CONFIG, 512 << 10)
            .map_err(io::Error::other)?
            .ok_or_else(|| fail("NATIVE_STORAGE_PREFERENCES_REQUIRED"))?;
        let prefs: Preferences =
            serde_json::from_slice(&config).map_err(|_| fail("PROFILE_CORRUPT"))?;
        if !matches!(prefs.format_version, 1 | 2) {
            return Err(fail("PROFILE_VERSION_UNSUPPORTED"));
        }
        if preview && prefs.format_version != 2 {
            return Err(fail("PROFILE_EVALUATION_PREVIEW_NOT_CONFIGURED"));
        }
        prefs
            .policy
            .validate()
            .map_err(|_| fail("PROFILE_POLICY_INVALID"))?;
        let link = prefs
            .participation
            .link
            .as_ref()
            .ok_or_else(|| fail("PROFILE_LINK_MISSING"))?;
        let credentials = dir
            .child("credentials", false)
            .map_err(|_| fail("PROFILE_KEY_MISSING"))?;
        let identity_bytes = credentials
            .read("identity.json", 8192)
            .map_err(io::Error::other)?
            .ok_or_else(|| fail("PROFILE_KEY_MISSING"))?;
        let identity_bytes = zeroize::Zeroizing::new(identity_bytes);
        let identity: Identity =
            serde_json::from_slice(&identity_bytes).map_err(|_| fail("PROFILE_KEY_INVALID"))?;
        if identity.version != 1 || !identity.sealed {
            return Err(fail("PROFILE_KEY_FORMAT_UNSUPPORTED"));
        }
        let public = PublicIdentity::from_spki_b64(&identity.public_key)
            .map_err(|_| fail("PROFILE_KEY_INVALID"))?;
        let worker = worker_store(link.worker_scope);
        let link_bytes = dir
            .child(&worker, false)
            .map_err(io::Error::other)?
            .read("worker-enrollment.json", 4096)
            .map_err(io::Error::other)?
            .ok_or_else(|| fail("PROFILE_ENROLLMENT_MISSING"))?;
        let enrollment: Enrollment =
            serde_json::from_slice(&link_bytes).map_err(|_| fail("PROFILE_ENROLLMENT_INVALID"))?;
        let endpoint =
            url::Url::parse(&enrollment.origin).map_err(|_| fail("PROFILE_ENROLLMENT_INVALID"))?;
        let pin = kvalah_transport::parse_certificate_pin(&enrollment.pin)
            .map_err(|_| fail("PROFILE_ENROLLMENT_INVALID"))?;
        let coordinator = PublicIdentity::from_spki_b64(&enrollment.coordinator_key)
            .map_err(|_| fail("PROFILE_ENROLLMENT_INVALID"))?;
        if endpoint.scheme() != "https"
            || endpoint.host().is_none()
            || endpoint.path() != "/"
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || enrollment.project.is_empty()
            || enrollment.project.len() > 128
            || enrollment.device != identity.device_id
            || enrollment.key_digest != public.digest()
            || *link != Link::scoped(&enrollment, link.worker_scope)
        {
            return Err(fail("PROFILE_IDENTITY_OR_AUTHORITY_CHANGED"));
        }
        let scope = digest(&serde_json::to_vec(&(
            FORMAT,
            dir.identity().map_err(io::Error::other)?,
            &worker,
            &enrollment,
            public.digest(),
            coordinator.digest(),
            pin,
            preview,
        ))?);
        let plan = digest(&serde_json::to_vec(&(
            scope,
            digest(&config),
            digest(&identity_bytes),
            digest(&link_bytes),
        ))?);
        Ok(Self {
            credentials,
            worker,
            enrollment,
            public,
            scope,
            plan,
            evaluation_consent: prefs.participation.evaluation_allowed(),
        })
    }

    fn prove(&self, identity: &TransferIdentity) -> io::Result<()> {
        if identity.device != self.enrollment.device
            || identity.keys.identity().digest() != self.public.digest()
        {
            return Err(fail("PROFILE_KEY_DOES_NOT_MATCH"));
        }
        identity
            .keys
            .prove_workspace(
                &self.public,
                self.scope.as_bytes(),
                &super::super::random::<32>()?,
            )
            .map_err(|_| fail("PROFILE_KEY_PROOF_FAILED"))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    format: String,
    scope: Sha256Digest,
    approved_plan: Sha256Digest,
    preview: bool,
    envelope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transaction: Option<Sha256Digest>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    format: String,
    scope: Sha256Digest,
    approved_plan: Sha256Digest,
    preview: bool,
    transaction: Sha256Digest,
}

impl Pending {
    fn read(credentials: &Directory) -> io::Result<Option<Self>> {
        credentials
            .read(PENDING, 4096)
            .map_err(io::Error::other)?
            .map(|bytes| {
                let value: Self = serde_json::from_slice(&bytes)
                    .map_err(|_| fail("PROFILE_HANDOFF_PENDING_CORRUPT"))?;
                if value.format != PENDING_FORMAT {
                    return Err(fail("PROFILE_HANDOFF_PENDING_CORRUPT"));
                }
                Ok(value)
            })
            .transpose()
    }

    fn begin(binding: &Binding, preview: bool) -> io::Result<Self> {
        if let Some(pending) = Self::read(&binding.credentials)? {
            if pending.scope != binding.scope
                || pending.approved_plan != binding.plan
                || pending.preview != preview
            {
                return Err(fail("PROFILE_HANDOFF_PENDING_CHANGED"));
            }
            return Ok(pending);
        }
        let pending = Self {
            format: PENDING_FORMAT.to_owned(),
            scope: binding.scope,
            approved_plan: binding.plan,
            preview,
            transaction: Sha256Digest::from_bytes(super::super::random::<32>()?),
        };
        // Give the Keychain account a durable, exclusive owner before the
        // first OS write. A retry can then find the same, exact account.
        binding
            .credentials
            .create(PENDING, &serde_json::to_vec(&pending)?)
            .map_err(io::Error::other)?;
        Ok(pending)
    }

    fn remove(&self, binding: &Binding) -> io::Result<()> {
        if !Self::read(&binding.credentials)?.is_some_and(|current| {
            current.transaction == self.transaction
                && current.scope == self.scope
                && current.approved_plan == self.approved_plan
                && current.preview == self.preview
        }) {
            return Err(fail("PROFILE_HANDOFF_PENDING_CHANGED"));
        }
        binding
            .credentials
            .remove(PENDING)
            .map_err(io::Error::other)
    }
}

fn credential_scope(
    binding: Sha256Digest,
    approved_plan: Sha256Digest,
    transaction: Option<Sha256Digest>,
) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"kvalah-workspace-credential/1");
    digest.update(binding.as_bytes());
    digest.update(approved_plan.as_bytes());
    if let Some(transaction) = transaction {
        digest.update(transaction.as_bytes());
    }
    digest.finalize().into()
}

fn read_receipt(credentials: &Directory) -> io::Result<Option<Receipt>> {
    credentials
        .read(RECEIPT, RECEIPT_LIMIT)
        .map_err(io::Error::other)?
        .as_deref()
        .map(decode_receipt)
        .transpose()
}

fn decode_receipt(data: &[u8]) -> io::Result<Receipt> {
    let item: Receipt =
        serde_json::from_slice(data).map_err(|_| fail("PROFILE_HANDOFF_CORRUPT"))?;
    if item.format != FORMAT {
        return Err(fail("PROFILE_HANDOFF_UNSUPPORTED"));
    }
    Ok(item)
}

#[derive(Default, Serialize)]
pub(in crate::http) struct Inspection {
    record_present: bool,
    binding_verified: bool,
    credential_open_verified: Option<bool>,
    service_open_ready: bool,
    preparation_pending: bool,
    pub(super) verification: Option<Sha256Digest>,
}

fn verification(binding: &Binding, bytes: &[u8]) -> Sha256Digest {
    let mut hasher = Sha256::new();
    hasher.update(b"kvalah-workspace-key-verification/1");
    hasher.update(binding.plan.as_bytes());
    hasher.update(digest(bytes).as_bytes());
    Sha256Digest::from_bytes(hasher.finalize().into())
}

pub(super) fn inspect(dir: &Directory) -> Inspection {
    let mut report = Inspection::default();
    let Ok(credentials) = dir.child("credentials", false) else {
        return report;
    };
    report.preparation_pending = credentials.open_file(PENDING).is_ok();
    let bytes = match credentials.read(RECEIPT, RECEIPT_LIMIT) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return report,
        Err(_) => {
            report.record_present = credentials.open_file(RECEIPT).is_ok();
            return report;
        }
    };
    report.record_present = true;
    if let Ok(receipt) = decode_receipt(&bytes)
        && let Ok(binding) = Binding::load(dir, receipt.preview)
        && receipt.scope == binding.scope
    {
        report.binding_verified = true;
        report.verification = Some(verification(&binding, &bytes));
    }
    report
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::http) struct VerificationRequest {
    path: PathBuf,
    verification: Sha256Digest,
}

#[derive(Serialize)]
pub(in crate::http) struct Verification {
    record_present: bool,
    binding_verified: bool,
    credential_open_verified: bool,
    service_open_ready: bool,
    error: Option<&'static str>,
}

pub(in crate::http) fn verify(request: VerificationRequest) -> io::Result<Verification> {
    let path = profile_path(&request.path)?;
    let dir = Directory::open(&path).map_err(io::Error::other)?;
    let _writer = lock(&dir)?;
    verify_directory(&path, &dir)?;
    let credentials = dir
        .child("credentials", false)
        .map_err(|_| fail("PROFILE_KEY_MISSING"))?;
    let bytes = credentials
        .read(RECEIPT, RECEIPT_LIMIT)
        .map_err(io::Error::other)?
        .ok_or_else(|| fail("PROFILE_HANDOFF_REQUIRED"))?;
    let receipt = decode_receipt(&bytes)?;
    let binding = Binding::load(&dir, receipt.preview)?;
    if receipt.scope != binding.scope || verification(&binding, &bytes) != request.verification {
        return Err(fail("PROFILE_APPROVAL_STALE"));
    }
    let worker_profile = Profile::open(&path.join(&binding.worker)).map_err(io::Error::other)?;
    let _worker = worker_profile
        .writer(Backend::Rust)
        .map_err(|_| fail("PROFILE_WORKER_BUSY"))?;
    let credential = read_identity(&binding, &receipt);
    let credential_open_verified = credential.is_ok();
    let workspace_available = dir.child("workspace", false).is_ok();
    let error = match credential {
        Err(error) if error.to_string() == "PROFILE_SYSTEM_KEY_UNAVAILABLE" => {
            Some("PROFILE_SYSTEM_KEY_UNAVAILABLE")
        }
        Err(_) => Some("PROFILE_KEY_PROOF_FAILED"),
        Ok(_) if !workspace_available => Some("PROFILE_WORKSPACE_UNAVAILABLE"),
        Ok(_) => None,
    };
    Ok(Verification {
        record_present: true,
        binding_verified: true,
        credential_open_verified,
        service_open_ready: error.is_none(),
        error,
    })
}

fn read_identity(binding: &Binding, receipt: &Receipt) -> io::Result<TransferIdentity> {
    if receipt.scope != binding.scope {
        return Err(fail("PROFILE_IDENTITY_OR_AUTHORITY_CHANGED"));
    }
    let envelope = STANDARD
        .decode(&receipt.envelope)
        .map_err(|_| fail("PROFILE_HANDOFF_CORRUPT"))?;
    let scope = credential_scope(receipt.scope, receipt.approved_plan, receipt.transaction);
    let frame =
        credentials::open(&scope, &envelope).map_err(|_| fail("PROFILE_SYSTEM_KEY_UNAVAILABLE"))?;
    let identity = TransferIdentity::from_frame(&frame, receipt.preview)?;
    binding.prove(&identity)?;
    Ok(identity)
}

pub(in crate::http) fn open(dir: &Directory) -> io::Result<TransferIdentity> {
    let credentials = dir
        .child("credentials", false)
        .map_err(|_| fail("PROFILE_KEY_MISSING"))?;
    let receipt = read_receipt(&credentials)?.ok_or_else(|| fail("PROFILE_HANDOFF_REQUIRED"))?;
    let binding = Binding::load(dir, receipt.preview)?;
    read_identity(&binding, &receipt)
}

pub(in crate::http) fn announce(path: &Path, preview: bool) -> io::Result<()> {
    let path = profile_path(path)?;
    let dir = Directory::open(&path).map_err(io::Error::other)?;
    let _writer = lock(&dir)?;
    let binding = Binding::load(&dir, preview)?;
    if binding.evaluation_consent && !preview {
        return Err(fail("PROFILE_REQUIRES_EVALUATION_PREVIEW"));
    }
    let mut output = io::stdout().lock();
    serde_json::to_writer(
        &mut output,
        &serde_json::json!({
            "format": FORMAT,
            "plan": binding.plan,
            "device": binding.enrollment.device,
            "project": binding.enrollment.project,
            "endpoint": binding.enrollment.origin,
            "pin": binding.enrollment.pin,
            "evaluation_preview": preview,
            "preparation_pending": binding.credentials.open_file(PENDING).is_ok(),
        }),
    )?;
    writeln!(output)
}

/// A registered Native Storage profile has a pre-existing, durable lock.
fn lock(dir: &Directory) -> io::Result<File> {
    let lock = dir
        .open_file(WRITER)
        .map_err(|_| fail("PROFILE_WRITER_MISSING"))?;
    lock.try_lock().map_err(|_| fail("PROFILE_WRITER_BUSY"))?;
    Ok(lock)
}

pub(in crate::http) fn prepare(
    path: &Path,
    plan: Sha256Digest,
    preview: bool,
    discard: bool,
) -> io::Result<()> {
    let frame = TransferIdentity::read_frame()?;
    let path = profile_path(path)?;
    let dir = Directory::open(&path).map_err(io::Error::other)?;
    let _writer = lock(&dir)?;
    let binding = Binding::load(&dir, preview)?;
    let profile = Profile::open(&path.join(&binding.worker)).map_err(io::Error::other)?;
    // Standalone Worker commands can own this inner database independently.
    let _worker = profile
        .writer(Backend::Rust)
        .map_err(|_| fail("PROFILE_WORKER_BUSY"))?;
    let _resources = crate::ownership::lock_quiescent(&dir)?;
    if discard {
        return discard_pending(&path, &dir, &binding, &frame, plan, preview);
    }
    if read_receipt(&binding.credentials)?.is_none()
        && kvalah_worker::unresolved_handoff(&profile)
            .map_err(|_| fail("PROFILE_AUTHORITY_UNCONFIRMED"))?
    {
        return Err(fail("PROFILE_AUTHORITY_UNCONFIRMED"));
    }
    apply(&path, &dir, &binding, &frame, plan, preview)
}

fn discard_pending(
    path: &Path,
    dir: &Directory,
    binding: &Binding,
    frame: &[u8],
    plan: Sha256Digest,
    preview: bool,
) -> io::Result<()> {
    if binding.plan != plan {
        return Err(fail("PROFILE_APPROVAL_STALE"));
    }
    let identity = TransferIdentity::from_frame(frame, preview)?;
    binding.prove(&identity)?;
    let Some(pending) = Pending::read(&binding.credentials)? else {
        return Ok(());
    };
    if pending.scope != binding.scope || pending.preview != preview {
        return Err(fail("PROFILE_HANDOFF_PENDING_CHANGED"));
    }
    verify_directory(path, dir)?;
    if let Some(receipt) = read_receipt(&binding.credentials)? {
        // A crash after publication can leave the journal behind. The
        // published credential and its OS item still belong to that receipt.
        if receipt.transaction != Some(pending.transaction)
            || receipt.approved_plan != pending.approved_plan
        {
            return Err(fail("PROFILE_HANDOFF_PENDING_CHANGED"));
        }
        read_identity(binding, &receipt)?;
        return pending.remove(binding);
    }
    let scope = credential_scope(
        pending.scope,
        pending.approved_plan,
        Some(pending.transaction),
    );
    credentials::discard_pending(&scope, frame)
        .map_err(|_| fail("PROFILE_HANDOFF_CLEANUP_UNCONFIRMED"))?;
    pending.remove(binding)
}

pub(super) fn prepare_import(path: &Path, dir: &Directory, frame: &[u8]) -> io::Result<()> {
    let _writer = lock(dir)?;
    let binding = Binding::load(dir, false)?;
    apply(path, dir, &binding, frame, binding.plan, false)
}

fn apply(
    path: &Path,
    dir: &Directory,
    binding: &Binding,
    frame: &[u8],
    plan: Sha256Digest,
    preview: bool,
) -> io::Result<()> {
    if plan != binding.plan {
        return Err(fail("PROFILE_APPROVAL_STALE"));
    }
    if binding.evaluation_consent && !preview {
        return Err(fail("PROFILE_REQUIRES_EVALUATION_PREVIEW"));
    }
    let identity = TransferIdentity::from_frame(frame, preview)?;
    binding.prove(&identity)?;
    if let Some(receipt) = read_receipt(&binding.credentials)? {
        read_identity(binding, &receipt)?;
        if let Some(pending) = Pending::read(&binding.credentials)? {
            if receipt.transaction != Some(pending.transaction)
                || receipt.approved_plan != pending.approved_plan
                || pending.scope != binding.scope
                || pending.preview != preview
            {
                return Err(fail("PROFILE_HANDOFF_PENDING_CHANGED"));
            }
            return pending.remove(binding);
        }
        return Ok(());
    }

    let pending = Pending::begin(binding, preview)?;
    let scope = credential_scope(binding.scope, plan, Some(pending.transaction));
    let protected =
        credentials::protect(&scope, frame).map_err(|_| fail("PROFILE_SYSTEM_KEY_UNAVAILABLE"))?;
    let receipt = Receipt {
        format: FORMAT.to_owned(),
        scope: binding.scope,
        approved_plan: plan,
        preview,
        envelope: STANDARD.encode(protected),
        transaction: Some(pending.transaction),
    };
    read_identity(binding, &receipt)?;
    verify_directory(path, dir)?;
    if Binding::load(dir, preview)?.plan != plan {
        return Err(fail("PROFILE_APPROVAL_STALE"));
    }
    // This atomic create is the only publication. Neither the old safeStorage
    // record nor the Worker SQLite, WAL, outbox, lease or receipt paths move.
    binding
        .credentials
        .create(RECEIPT, &serde_json::to_vec(&receipt)?)
        .map_err(io::Error::other)?;
    pending.remove(binding)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    const PUBLIC: &str = "MCowBQYDK2VwAyEA11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=";

    struct Fixture {
        _scratch: tempfile::TempDir,
        path: PathBuf,
        dir: Directory,
        frame: Vec<u8>,
        enrollment: serde_json::Value,
    }

    fn fixture() -> Fixture {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("rust-storage");
        fs::create_dir(&path).unwrap();
        let dir = Directory::open(&path).unwrap();
        dir.create(WRITER, b"").unwrap();
        let credentials = dir.child("credentials", true).unwrap();
        credentials
            .create(
                "identity.json",
                &serde_json::to_vec(&json!({
                    "version":1,"device_id":"dev-fixture","public_key":PUBLIC,
                    "sealed":true,"private_key":"synthetic-os-record",
                }))
                .unwrap(),
            )
            .unwrap();
        let profile = Profile::create(&path.join(worker_store(None)), Backend::Rust).unwrap();
        let worker = Directory::open(profile.path()).unwrap();
        let public = PublicIdentity::from_spki_b64(PUBLIC).unwrap();
        let enrollment = json!({
            "origin":"https://127.0.0.1:47118","pin":"F".repeat(64),"device":"dev-fixture",
            "key_digest":public.digest(),"project":"fixture","coordinator_key":PUBLIC,
        });
        worker
            .create(
                "worker-enrollment.json",
                &serde_json::to_vec(&enrollment).unwrap(),
            )
            .unwrap();
        // RFC 8032 test vector 1, in Ed25519 PKCS#8 for the anonymous pipe.
        let key = [
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20, 0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4,
            0x92, 0xec, 0x2c, 0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b,
            0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
        ];
        let frame = serde_json::to_vec(&json!({
            "device":"dev-fixture","public_key":PUBLIC,"pkcs8":STANDARD.encode(key)
        }))
        .unwrap();
        let fixture = Fixture {
            _scratch: scratch,
            path,
            dir,
            frame,
            enrollment,
        };
        write_prefs(&fixture, true);
        fixture
    }

    fn write_prefs(fixture: &Fixture, paused: bool) {
        fixture.dir.replace(CONFIG, &serde_json::to_vec(&json!({
            "enabled":true, "participation":{"paused":paused,"link":{
                "endpoint":fixture.enrollment["origin"],"fingerprint":fixture.enrollment["pin"],
                "device_id":fixture.enrollment["device"],"project_id":fixture.enrollment["project"]
            }}
        })).unwrap()).unwrap();
    }

    #[test]
    fn rejects_changed_plan_wrong_device_and_a_second_writer() {
        let fixture = fixture();
        let before = Binding::load(&fixture.dir, false).unwrap();
        let _writer = lock(&fixture.dir).unwrap();
        assert_eq!(
            lock(&fixture.dir).unwrap_err().to_string(),
            "PROFILE_WRITER_BUSY"
        );
        write_prefs(&fixture, false);
        let after = Binding::load(&fixture.dir, false).unwrap();
        assert_eq!(before.scope, after.scope);
        assert_ne!(before.plan, after.plan);
        assert_eq!(
            apply(
                &fixture.path,
                &fixture.dir,
                &after,
                &fixture.frame,
                before.plan,
                false
            )
            .unwrap_err()
            .to_string(),
            "PROFILE_APPROVAL_STALE"
        );
        let mut frame: serde_json::Value = serde_json::from_slice(&fixture.frame).unwrap();
        frame["device"] = json!("dev-another");
        assert_eq!(
            apply(
                &fixture.path,
                &fixture.dir,
                &after,
                &serde_json::to_vec(&frame).unwrap(),
                after.plan,
                false
            )
            .unwrap_err()
            .to_string(),
            "PROFILE_KEY_DOES_NOT_MATCH"
        );
        assert!(!inspect(&fixture.dir).record_present);
        assert!(read_receipt(&after.credentials).unwrap().is_none());
        assert_eq!(
            open(&fixture.dir).err().unwrap().to_string(),
            "PROFILE_HANDOFF_REQUIRED"
        );
    }

    #[test]
    fn rejects_mismatched_pin_and_local_secret_proof() {
        let fixture = fixture();
        let binding = Binding::load(&fixture.dir, false).unwrap();
        let identity = TransferIdentity::from_frame(&fixture.frame, false).unwrap();
        binding.prove(&identity).unwrap();
        let worker = fixture.dir.child(&binding.worker, false).unwrap();
        let mut tampered = fixture.enrollment.clone();
        tampered["pin"] = json!("c".repeat(64));
        worker
            .replace(
                "worker-enrollment.json",
                &serde_json::to_vec(&tampered).unwrap(),
            )
            .unwrap();
        assert_eq!(
            Binding::load(&fixture.dir, false)
                .err()
                .unwrap()
                .to_string(),
            "PROFILE_IDENTITY_OR_AUTHORITY_CHANGED"
        );
    }

    #[cfg(windows)]
    #[test]
    fn system_protected_receipt_reopens_in_place_and_preserves_input() {
        let fixture = fixture();
        let binding = Binding::load(&fixture.dir, false).unwrap();
        let worker = fixture.dir.child(&binding.worker, false).unwrap();
        let stored_key = binding
            .credentials
            .read("identity.json", 8192)
            .unwrap()
            .unwrap();
        let stored_enrollment = worker
            .read("worker-enrollment.json", 4096)
            .unwrap()
            .unwrap();
        let config = fixture.dir.read(CONFIG, 512 << 10).unwrap().unwrap();
        apply(
            &fixture.path,
            &fixture.dir,
            &binding,
            &fixture.frame,
            binding.plan,
            false,
        )
        .unwrap();
        let inspection = inspect(&fixture.dir);
        assert!(inspection.record_present && inspection.binding_verified);
        assert!(!inspection.service_open_ready);
        assert_eq!(inspection.credential_open_verified, None);
        assert_eq!(
            open(&fixture.dir).unwrap().device,
            binding.enrollment.device
        );
        let published = binding
            .credentials
            .read(RECEIPT, RECEIPT_LIMIT)
            .unwrap()
            .unwrap();
        assert!(
            !published
                .windows(fixture.frame.len())
                .any(|piece| piece == fixture.frame)
        );
        apply(
            &fixture.path,
            &fixture.dir,
            &binding,
            &fixture.frame,
            binding.plan,
            false,
        )
        .unwrap();
        assert_eq!(
            binding
                .credentials
                .read(RECEIPT, RECEIPT_LIMIT)
                .unwrap()
                .unwrap(),
            published
        );
        assert_eq!(
            binding
                .credentials
                .read("identity.json", 8192)
                .unwrap()
                .unwrap(),
            stored_key
        );
        assert_eq!(
            worker
                .read("worker-enrollment.json", 4096)
                .unwrap()
                .unwrap(),
            stored_enrollment
        );
        assert_eq!(
            fixture.dir.read(CONFIG, 512 << 10).unwrap().unwrap(),
            config
        );
        write_prefs(&fixture, false);
        assert!(
            open(&fixture.dir).is_ok(),
            "an authorized pause change is not a new identity"
        );
        let mut receipt: Receipt = serde_json::from_slice(&published).unwrap();
        receipt.approved_plan = digest(b"unapproved");
        binding
            .credentials
            .replace(RECEIPT, &serde_json::to_vec(&receipt).unwrap())
            .unwrap();
        assert_eq!(
            open(&fixture.dir).err().unwrap().to_string(),
            "PROFILE_SYSTEM_KEY_UNAVAILABLE"
        );
    }

    #[test]
    fn pending_record_is_inert_and_can_be_reopened_or_discarded() {
        let fixture = fixture();
        let initial = Binding::load(&fixture.dir, false).unwrap();
        let staged = Pending::begin(&initial, false).unwrap();
        let retry = Pending::begin(&initial, false).unwrap();
        assert_eq!(retry.transaction, staged.transaction);
        assert!(inspect(&fixture.dir).preparation_pending);
        assert!(!inspect(&fixture.dir).binding_verified);
        assert!(read_receipt(&initial.credentials).unwrap().is_none());

        write_prefs(&fixture, false);
        let fresh = Binding::load(&fixture.dir, false).unwrap();
        assert_eq!(fresh.scope, initial.scope);
        assert_eq!(
            Pending::begin(&fresh, false).err().unwrap().to_string(),
            "PROFILE_HANDOFF_PENDING_CHANGED"
        );
        assert!(
            discard_pending(
                &fixture.path,
                &fixture.dir,
                &fresh,
                b"wrong key",
                fresh.plan,
                false,
            )
            .is_err()
        );
        assert_eq!(
            Pending::read(&initial.credentials)
                .unwrap()
                .unwrap()
                .transaction,
            staged.transaction
        );
        #[cfg(windows)]
        {
            discard_pending(
                &fixture.path,
                &fixture.dir,
                &fresh,
                &fixture.frame,
                fresh.plan,
                false,
            )
            .unwrap();
            assert!(Pending::read(&fresh.credentials).unwrap().is_none());
        }
    }

    #[test]
    fn unfinished_storage_lease_keeps_the_old_authority() {
        let fixture = fixture();
        let binding = Binding::load(&fixture.dir, false).unwrap();
        let worker = Profile::open(&fixture.path.join(&binding.worker)).unwrap();
        let _owner = worker.writer(Backend::Rust).unwrap();
        assert!(!kvalah_worker::unresolved_handoff(&worker).unwrap());
        let data = fixture.dir.child(&binding.worker, false).unwrap();
        data.create("storage-last-interruption.json", b"{}")
            .unwrap();
        assert!(kvalah_worker::unresolved_handoff(&worker).unwrap());
        assert!(!inspect(&fixture.dir).record_present);
        assert_eq!(
            data.read("storage-last-interruption.json", 64)
                .unwrap()
                .unwrap(),
            b"{}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn verification_separates_damaged_envelope_from_stale_binding_and_locked_writer() {
        let fixture = fixture();
        fixture.dir.child("workspace", true).unwrap();
        let binding = Binding::load(&fixture.dir, false).unwrap();
        let staged = Pending::begin(&binding, false).unwrap();
        let scope = credential_scope(staged.scope, staged.approved_plan, Some(staged.transaction));
        // Simulate process exit after protection and before the publication.
        credentials::protect(&scope, &fixture.frame).unwrap();
        assert!(read_receipt(&binding.credentials).unwrap().is_none());
        apply(
            &fixture.path,
            &fixture.dir,
            &binding,
            &fixture.frame,
            binding.plan,
            false,
        )
        .unwrap();
        assert!(Pending::read(&binding.credentials).unwrap().is_none());
        let request = |verification| VerificationRequest {
            path: fixture.path.clone(),
            verification,
        };
        let observed = inspect(&fixture.dir).verification.unwrap();
        {
            let _writer = lock(&fixture.dir).unwrap();
            assert_eq!(
                verify(request(observed)).err().unwrap().to_string(),
                "PROFILE_WRITER_BUSY"
            );
        }
        let good = verify(request(observed)).unwrap();
        assert!(good.credential_open_verified && good.service_open_ready);
        let mut receipt = read_receipt(&binding.credentials).unwrap().unwrap();
        // Keep the correct scope and change only the OS envelope.
        receipt.envelope = STANDARD.encode(b"broken DPAPI");
        binding
            .credentials
            .replace(RECEIPT, &serde_json::to_vec(&receipt).unwrap())
            .unwrap();
        assert_eq!(
            verify(request(observed)).err().unwrap().to_string(),
            "PROFILE_APPROVAL_STALE"
        );
        let bad = inspect(&fixture.dir);
        assert!(bad.record_present && bad.binding_verified);
        assert!(!bad.service_open_ready && bad.credential_open_verified.is_none());
        let checked = verify(request(bad.verification.unwrap())).unwrap();
        assert!(!checked.credential_open_verified && !checked.service_open_ready);
        assert_eq!(checked.error, Some("PROFILE_SYSTEM_KEY_UNAVAILABLE"));
        // A crash after the receipt write must never remove the published item.
        binding
            .credentials
            .create(PENDING, &serde_json::to_vec(&staged).unwrap())
            .unwrap();
        assert!(
            discard_pending(
                &fixture.path,
                &fixture.dir,
                &binding,
                &fixture.frame,
                binding.plan,
                false,
            )
            .is_err()
        );
        assert!(read_receipt(&binding.credentials).unwrap().is_some());
    }
}
