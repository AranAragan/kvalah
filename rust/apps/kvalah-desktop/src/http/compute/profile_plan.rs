//! Read-only inspection of a user-selected profile before credential handoff.
use super::{
    ApiError, ApiResult, CONFIG, DeviceId, Directory, Enrollment, Preferences, bridge_error,
    invalid, participation,
};
use kvalah_core::ErrorCode;
use kvalah_security::PublicIdentity;
use serde::{Deserialize, Serialize};
use std::path::Path;
use zeroize::Zeroizing;

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Node,
    NativeStorage,
    LocalStandalone,
}

#[derive(Deserialize)]
struct Identity {
    version: u8,
    device_id: DeviceId,
    public_key: String,
    sealed: bool,
}

#[derive(Serialize)]
pub(in crate::http) struct ProfilePlan {
    format: &'static str,
    kind: Kind,
    credential: &'static str,
    registration: &'static str,
    writer: &'static str,
    verify_path: Option<std::path::PathBuf>,
    handoff: super::registered::Inspection,
    storage_consent: Option<bool>,
    evaluation_consent: Option<bool>,
    paused: Option<bool>,
    node_cutover: Option<serde_json::Value>,
}

fn child(dir: &Directory, name: &str) -> ApiResult<Option<Directory>> {
    match dir.child(name, false) {
        Ok(child) => Ok(Some(child)),
        Err(error) if error.code == ErrorCode::NotFound => Ok(None),
        Err(error) => Err(bridge_error(error)),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::http) struct Selection {
    pub(super) path: std::path::PathBuf,
    #[serde(default)]
    source: Option<Kind>,
}

pub(in crate::http) fn inspect(selection: Selection) -> ApiResult<ProfilePlan> {
    let path: &Path = &selection.path;
    if !path.is_absolute() {
        return Err(invalid());
    }
    let root = Directory::open(path).map_err(bridge_error)?;
    if selection.source == Some(Kind::LocalStandalone) {
        if !crate::local_workspace::recognized(&root).map_err(bridge_error)? {
            return Err(ApiError::blocked("PROFILE_LAYOUT_UNKNOWN"));
        }
        return Ok(ProfilePlan {
            format: "kvalah-profile-assessment/1",
            kind: Kind::LocalStandalone,
            credential: "local_only",
            registration: "local_only",
            writer: "unverified",
            verify_path: None,
            handoff: super::registered::Inspection::default(),
            storage_consent: None,
            evaluation_consent: None,
            paused: None,
            node_cutover: None,
        });
    }
    let native_path = if selection.source == Some(Kind::Node) {
        None
    } else if path.file_name().is_some_and(|name| name == "rust-storage") {
        Some(path.to_path_buf())
    } else {
        child(&root, "rust-storage")?.map(|_| path.join("rust-storage"))
    };
    let node = if selection.source == Some(Kind::NativeStorage) {
        None
    } else if path.file_name().is_some_and(|name| name == "compute-v2") {
        Some(Directory::open(path).map_err(bridge_error)?)
    } else if let Some(data) = child(&root, "data")? {
        child(&data, "compute-v2")?
    } else {
        child(&root, "compute-v2")?
    };
    let (kind, directory) = match (&native_path, node) {
        (Some(path), None) => (
            Kind::NativeStorage,
            Directory::open(path).map_err(bridge_error)?,
        ),
        (None, Some(node)) => (Kind::Node, node),
        (None, None) => return Err(ApiError::blocked("PROFILE_LAYOUT_UNKNOWN")),
        (Some(_), Some(_)) => return Err(ApiError::blocked("PROFILE_LAYOUT_AMBIGUOUS")),
    };
    let mut plan = ProfilePlan {
        format: "kvalah-profile-assessment/1",
        kind,
        credential: "missing",
        registration: "not_verified",
        writer: "unverified",
        verify_path: None,
        handoff: super::registered::Inspection::default(),
        storage_consent: None,
        evaluation_consent: None,
        paused: None,
        node_cutover: None,
    };
    let key_dir = if kind == Kind::NativeStorage {
        "credentials"
    } else {
        "identity"
    };
    let identity = child(&directory, key_dir)?
        .map(|dir| dir.read("identity.json", 8192))
        .transpose()
        .map_err(bridge_error)?
        .flatten()
        .map(Zeroizing::new)
        .map(|bytes| serde_json::from_slice::<Identity>(&bytes).map_err(|_| invalid()))
        .transpose()?;
    let public = identity
        .as_ref()
        .map(|record| {
            if record.version != 1 {
                return Err(invalid());
            }
            plan.credential = if record.sealed {
                "os_sealed"
            } else {
                "unsealed"
            };
            PublicIdentity::from_spki_b64(&record.public_key).map_err(bridge_error)
        })
        .transpose()?;
    if kind == Kind::Node {
        // A selected Compute directory remains inspectable. Only the explicit
        // shell root can be used to authorize a handoff of its registration.
        plan.node_cutover = Some(super::node_profile::assessment(path));
        return Ok(plan);
    }
    let mut writer_guard = None;
    plan.writer = match directory.open_file(".kvalah-desktop-writer") {
        Ok(file) if file.try_lock_shared().is_ok() => {
            writer_guard = Some(file);
            "idle_at_inspection"
        }
        Ok(_) => "busy_or_inaccessible",
        Err(error) if error.code == ErrorCode::NotFound => "unverified",
        Err(_) => "busy_or_inaccessible",
    };
    if let Some(config) = directory.read(CONFIG, 512 << 10).map_err(bridge_error)? {
        let config: Preferences = serde_json::from_slice(&config).map_err(|_| invalid())?;
        let participation = config.participation;
        plan.storage_consent = Some(participation.storage_allowed());
        plan.evaluation_consent = Some(participation.evaluation_allowed());
        plan.paused = Some(participation.paused);
        if let (Some(link), Some(identity), Some(public)) = (participation.link, identity, public) {
            let directory = child(&directory, &participation::worker_store(link.worker_scope))?;
            let saved = directory
                .map(|dir| dir.read("worker-enrollment.json", 4096))
                .transpose()
                .map_err(bridge_error)?
                .flatten();
            let saved: Option<Enrollment> = saved
                .as_ref()
                .map(|bytes| serde_json::from_slice(bytes).map_err(|_| invalid()))
                .transpose()?;
            plan.registration = match saved {
                Some(enrollment)
                    if participation::Link::scoped(&enrollment, link.worker_scope) == link
                        && enrollment.device == identity.device_id
                        && enrollment.key_digest == public.digest() =>
                {
                    "stored_identity_matches"
                }
                Some(_) => "stored_identity_mismatch",
                None => "enrollment_missing",
            };
        }
    }
    plan.handoff = super::registered::inspect(&directory);
    if plan.registration == "stored_identity_matches"
        && writer_guard.is_some()
        && plan.handoff.verification.is_some()
    {
        plan.verify_path = native_path;
    }
    drop(writer_guard);
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn native_assessment_requires_the_exact_device_key_and_pin() {
        let scratch = tempfile::tempdir().unwrap();
        let data = scratch.path().join("rust-storage");
        let creds = data.join("credentials");
        let worker = data.join("compute-rust-worker");
        fs::create_dir_all(&creds).unwrap();
        fs::create_dir_all(&worker).unwrap();
        let public = "MCowBQYDK2VwAyEA11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=";
        let key = PublicIdentity::from_spki_b64(public).unwrap();
        let device = "dev-fixture";
        let endpoint = "https://127.0.0.1:47118";
        let pin = "f".repeat(64);
        fs::write(
            creds.join("identity.json"),
            json!({
                "version":1,"device_id":device,"public_key":public,"sealed":true
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            data.join(CONFIG),
            json!({"participation":{"paused":true,"link":{
                "device_id":device,"project_id":"fixture","fingerprint":pin,"endpoint":endpoint
            }}})
            .to_string(),
        )
        .unwrap();
        let file = worker.join("worker-enrollment.json");
        let mut enrollment = json!({
            "device":device,"project":"fixture","pin":pin,"origin":endpoint,
            "coordinator_key":public,"key_digest":key.digest()
        });
        fs::write(&file, enrollment.to_string()).unwrap();
        let check = || {
            inspect(Selection {
                path: scratch.path().to_path_buf(),
                source: None,
            })
            .unwrap()
        };
        let report = check();
        assert_eq!(report.registration, "stored_identity_matches");
        assert_eq!(report.paused, Some(true));
        enrollment["pin"] = json!("c".repeat(64));
        fs::write(&file, enrollment.to_string()).unwrap();
        assert_eq!(check().registration, "stored_identity_mismatch");
        assert_eq!(fs::read_to_string(&file).unwrap(), enrollment.to_string());
    }

    #[test]
    fn legacy_assessment_never_copies_credentials_or_claims_enrollment() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().join("data/compute-v2/identity");
        fs::create_dir_all(&dir).unwrap();
        let public = "MCowBQYDK2VwAyEA11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=";
        let fixture = json!({
            "version":1,"device_id":"dev-fixture","sealed":true,
            "public_key":public,"private_key":"sealed-fixture-only"
        });
        let file = dir.join("identity.json");
        fs::write(&file, fixture.to_string()).unwrap();
        let report = inspect(Selection {
            path: scratch.path().to_path_buf(),
            source: None,
        })
        .unwrap();
        let encoded = serde_json::to_string(&report).unwrap();
        assert_eq!(report.credential, "os_sealed");
        assert_eq!(report.registration, "not_verified");
        assert!(!encoded.contains("sealed-fixture-only"));
        assert!(!encoded.contains("dev-fixture"));
        assert_eq!(fs::read_to_string(file).unwrap(), fixture.to_string());
    }

    #[test]
    fn coexistence_is_explicit_and_unselected_corruption_is_ignored() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let native = root.join("rust-storage");
        let node = root.join("data/compute-v2/identity");
        fs::create_dir_all(&native).unwrap();
        fs::create_dir_all(&node).unwrap();
        fs::write(native.join(CONFIG), b"corrupt config").unwrap();
        let select = |source| {
            inspect(Selection {
                path: root.to_path_buf(),
                source,
            })
        };
        assert_eq!(
            select(None).err().unwrap().code,
            Some("PROFILE_LAYOUT_AMBIGUOUS")
        );
        assert!(select(Some(Kind::Node)).unwrap().kind == Kind::Node);
        assert!(select(Some(Kind::NativeStorage)).is_err());

        fs::write(native.join(CONFIG), b"{}").unwrap();
        let dir = Directory::open(&native).unwrap();
        let writer = dir.lock_file(".kvalah-desktop-writer").unwrap();
        writer.try_lock().unwrap();
        let plan = select(Some(Kind::NativeStorage)).unwrap();
        assert_eq!(plan.writer, "busy_or_inaccessible");
        assert!(plan.verify_path.is_none());
        drop(writer);
        assert_eq!(
            select(Some(Kind::NativeStorage)).unwrap().writer,
            "idle_at_inspection"
        );

        let empty = root.join("empty");
        fs::create_dir(&empty).unwrap();
        let absent = inspect(Selection {
            path: empty,
            source: Some(Kind::NativeStorage),
        });
        assert_eq!(absent.err().unwrap().code, Some("PROFILE_LAYOUT_UNKNOWN"));
    }
}
