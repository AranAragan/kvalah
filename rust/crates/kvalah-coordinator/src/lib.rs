#![forbid(unsafe_code)]
//! Experimental KC2 Coordinator for isolated loopback profiles.

mod api;
mod desktop;
mod desktop_data;
mod enrollment;
mod evaluation;
mod lease;
mod legacy_fusion;
pub mod paired;
pub mod peer;
mod plan;
mod profile_boundary;
mod storage_delivery;
#[cfg(test)]
mod tests;
mod training;
mod updates;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{
    Signer, SigningKey,
    pkcs8::{DecodePrivateKey, EncodePublicKey},
};
use kvalah_core::{ErrorCode, KvalahError, Result, Timestamp};
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    hash::sha256,
};
use kvalah_security::PublicIdentity;
use kvalah_storage::{
    PersistentReplay, Profile, ReadCas, ReplayContext, Storage, Store, sql_error,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

pub use api::{Route, route};
pub use evaluation::EvaluationRequest;
pub use plan::{ExperimentPlan, LabVariant, RoundStage};
pub use training::TrainingRequest;
#[cfg(feature = "local-cpu-validation")]
pub use training::cpu_validation::CpuValidatorConfig;

pub const MAX_JSON: usize = 64 * 1024;
pub const MAX_UPDATE: usize = 8 * 1024 * 1024;
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    })
}

/// The operator provides only the identity generated for this laboratory profile.
pub struct LabIdentity {
    project: String,
    key: SigningKey,
    public: String,
}

impl LabIdentity {
    pub fn from_pkcs8(project: String, input: &str) -> Result<Self> {
        if !project
            .strip_prefix("proj-")
            .is_some_and(|id| hex_width(id, 12))
            || input.len() > 192
        {
            return Err(err(ErrorCode::InvalidSchema, "invalid laboratory identity"));
        }
        let der = Zeroizing::new(
            STANDARD
                .decode(input)
                .map_err(|_| err(ErrorCode::BadSignature, "invalid signing key encoding"))?,
        );
        let key = SigningKey::from_pkcs8_der(&der)
            .map_err(|_| err(ErrorCode::BadSignature, "invalid signing key"))?;
        let public = STANDARD.encode(
            key.verifying_key()
                .to_public_key_der()
                .map_err(|_| err(ErrorCode::BadSignature, "cannot encode public key"))?
                .as_bytes(),
        );
        PublicIdentity::from_spki_b64(&public)?;
        Ok(Self {
            project,
            key,
            public,
        })
    }

    fn sign(&self, value: &Value) -> Result<String> {
        Ok(STANDARD.encode(self.key.sign(&canonical(value)?).to_bytes()))
    }
}

pub struct Coordinator {
    store: Storage,
    cas: Arc<ReadCas>,
    replay: PersistentReplay,
    identity: Arc<LabIdentity>,
    clock: Clock,
    ready: AtomicBool,
    degraded: AtomicBool,
    automatic_transport: AtomicBool,
    storage_delivery: Arc<storage_delivery::Service>,
    evaluation_enabled: AtomicBool,
    training_enabled: AtomicBool,
    desktop_smoke_enabled: AtomicBool,
    update_verifier: Arc<tokio::sync::Mutex<()>>,
    fusion_reducer: tokio::sync::Mutex<()>,
    fusion_planner: tokio::sync::Mutex<()>,
    legacy_fusion_enabled: AtomicBool,
    challenges: Mutex<HashMap<String, u64>>,
    limits: Mutex<HashMap<String, api::Bucket>>,
    #[cfg(feature = "local-cpu-validation")]
    training_transport_fixture: Mutex<Option<api::TrainingTransportFixture>>,
}

impl Coordinator {
    pub async fn open(profile: Profile, identity: LabIdentity, clock: Clock) -> Result<Arc<Self>> {
        let store = tokio::task::spawn_blocking(move || Storage::open(profile, "rust04", 256))
            .await
            .map_err(|_| err(ErrorCode::Unavailable, "laboratory writer failed to start"))??;
        let cas = store.coordinator_cas()?.resolve().await?;
        let anchor =
            sha256(format!("{}\n{}", identity.project, identity.public).as_bytes()).to_string();
        store
            .transaction(Store::Coordinator, move |tx| {
                tx.execute_batch(include_str!("lab.sql"))
                    .map_err(sql_error)?;
                let saved: Option<String> = tx
                    .query_row(
                        "SELECT value FROM meta WHERE key='kvalah.rust.coordinator.lab_identity'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(sql_error)?;
                match saved {
                    Some(value) if value != anchor => {
                        return Err(err(
                            ErrorCode::BadSignature,
                            "laboratory identity does not match the profile",
                        ));
                    }
                    Some(_) => (),
                    None => {
                        tx.execute(
                            "INSERT INTO meta VALUES('kvalah.rust.coordinator.lab_identity',?)",
                            [anchor],
                        )
                        .map_err(sql_error)?;
                    }
                }
                Ok(())
            })?
            .resolve()
            .await?;
        let replay = PersistentReplay::new(store.clone(), ReplayContext::Enrollment);
        let coordinator = Arc::new(Self {
            store,
            cas: Arc::new(cas),
            replay,
            identity: Arc::new(identity),
            clock,
            ready: AtomicBool::new(false),
            degraded: AtomicBool::new(false),
            automatic_transport: AtomicBool::new(false),
            storage_delivery: Arc::new(storage_delivery::Service::new()?),
            evaluation_enabled: AtomicBool::new(false),
            training_enabled: AtomicBool::new(false),
            desktop_smoke_enabled: AtomicBool::new(false),
            update_verifier: Arc::new(tokio::sync::Mutex::new(())),
            fusion_reducer: tokio::sync::Mutex::new(()),
            fusion_planner: tokio::sync::Mutex::new(()),
            legacy_fusion_enabled: AtomicBool::new(false),
            challenges: Mutex::default(),
            limits: Mutex::default(),
            #[cfg(feature = "local-cpu-validation")]
            training_transport_fixture: Mutex::default(),
        });
        coordinator.recover().await?;
        coordinator.ready.store(true, Ordering::Release);
        Ok(coordinator)
    }

    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire) && !self.degraded.load(Ordering::Acquire)
    }

    pub fn stop(&self) {
        self.ready.store(false, Ordering::Release);
    }

    /// After its tasks are joined, the sole owner can release the SQLite profile.
    pub async fn close(self: Arc<Self>) -> Result<()> {
        let coordinator = Arc::try_unwrap(self)
            .map_err(|_| err(ErrorCode::Conflict, "laboratory coordinator still in use"))?;
        coordinator.stop();
        coordinator.store.close()?.resolve().await
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    fn active_time(&self) -> Result<Timestamp> {
        self.now().try_into()
    }

    async fn read<T: Send + 'static>(
        &self,
        op: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.store.read(Store::Coordinator, op)?.resolve().await
    }

    async fn write<T: Send + 'static>(
        &self,
        op: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.store
            .transaction(Store::Coordinator, move |tx| op(tx))?
            .resolve()
            .await
    }
}

fn canonical(document: &impl Serialize) -> Result<Vec<u8>> {
    let raw = serde_json::to_vec(document)
        .map_err(|_| err(ErrorCode::InvalidSchema, "cannot encode protocol document"))?;
    canonical_json(&raw, Limits::default())
}

fn record(value: &impl Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(|_| err(ErrorCode::InvalidSchema, "cannot encode state"))
}

fn decode<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    serde_json::from_str(text).map_err(|_| err(ErrorCode::HashMismatch, "invalid persisted record"))
}

fn text(value: &Value, max: usize) -> String {
    let mut used = 0;
    value
        .as_str()
        .unwrap_or_default()
        .chars()
        .take_while(|c| {
            used += c.len_utf16();
            used <= max
        })
        .collect()
}

fn err(code: ErrorCode, message: &'static str) -> KvalahError {
    KvalahError::new(code, message)
}

fn event(
    conn: &Connection,
    at: u64,
    status: (&str, &str),
    refs: (Option<&str>, Option<&str>, Option<&str>),
    detail: &Value,
) -> Result<()> {
    conn.execute("INSERT INTO events(ts,severity,code,experiment_id,device_id,task_id,details) VALUES(?,?,?,?,?,?,?)",
                 params![at,status.0,status.1,refs.0,refs.1,refs.2,record(detail)?]).map_err(sql_error)?;
    Ok(())
}

fn audit(conn: &Connection, at: u64, action: &str, detail: &Value) -> Result<()> {
    conn.execute(
        "INSERT INTO audit_log(ts,actor,action,details) VALUES(?,'admin',?,?)",
        params![at, action, record(detail)?],
    )
    .map_err(sql_error)?;
    Ok(())
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)
        .map_err(|_| err(ErrorCode::Unavailable, "randomness unavailable"))?;
    Ok(bytes)
}

fn hex_id<const N: usize>(prefix: &str) -> Result<String> {
    use std::fmt::Write;
    let mut id = String::with_capacity(prefix.len() + N * 2);
    id.push_str(prefix);
    for byte in random::<N>()? {
        write!(&mut id, "{byte:02x}").expect("write to String");
    }
    Ok(id)
}

fn hex_width(input: &str, n: usize) -> bool {
    input.len() == n
        && input
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
