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
}

fn credential_scope(binding: Sha256Digest, approved_plan: Sha256Digest) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"kvalah-workspace-credential/1");
    digest.update(binding.as_bytes());
    digest.update(approved_plan.as_bytes());
    digest.finalize().into()
}

fn read_receipt(credentials: &Directory) -> io::Result<Option<Receipt>> {
    credentials
        .read(RECEIPT, RECEIPT_LIMIT)
        .map_err(io::Error::other)?
        .map(|data| {
            let item: Receipt =
                serde_json::from_slice(&data).map_err(|_| fail("PROFILE_HANDOFF_CORRUPT"))?;
            if item.format != FORMAT {
                return Err(fail("PROFILE_HANDOFF_UNSUPPORTED"));
            }
            Ok(item)
        })
        .transpose()
}

pub(super) fn prepared(dir: &Directory) -> bool {
    dir.child("credentials", false)
        .ok()
        .and_then(|credentials| read_receipt(&credentials).ok().flatten())
        .is_some_and(|receipt| {
            Binding::load(dir, receipt.preview).is_ok_and(|binding| binding.scope == receipt.scope)
        })
}

fn read_identity(binding: &Binding, receipt: &Receipt) -> io::Result<TransferIdentity> {
    if receipt.scope != binding.scope {
        return Err(fail("PROFILE_IDENTITY_OR_AUTHORITY_CHANGED"));
    }
    let envelope = STANDARD
        .decode(&receipt.envelope)
        .map_err(|_| fail("PROFILE_HANDOFF_CORRUPT"))?;
    let scope = credential_scope(receipt.scope, receipt.approved_plan);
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

pub(in crate::http) fn prepare(path: &Path, plan: Sha256Digest, preview: bool) -> io::Result<()> {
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
    apply(&path, &dir, &binding, &frame, plan, preview)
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
        return Ok(());
    }

    let scope = credential_scope(binding.scope, plan);
    let protected =
        credentials::protect(&scope, frame).map_err(|_| fail("PROFILE_SYSTEM_KEY_UNAVAILABLE"))?;
    let receipt = Receipt {
        format: FORMAT.to_owned(),
        scope: binding.scope,
        approved_plan: plan,
        preview,
        envelope: STANDARD.encode(protected),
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
    Ok(())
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
        assert!(!prepared(&fixture.dir));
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
        assert!(prepared(&fixture.dir));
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
}
