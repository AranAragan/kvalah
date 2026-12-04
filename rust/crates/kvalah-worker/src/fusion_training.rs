//! Managed Expert Training over the enrolled Coordinator connection. The numerical
//! executor is the existing Python Sidecar; model selection and consent are local.
mod delivery;
mod run;

use crate::{Config, Result, State, Worker, failure, paths::Store, task::ARTIFACT_LIMIT, wire};
use kvalah_core::{AssignmentId, ErrorCode, Sha256Digest};
use kvalah_governor::Phase;
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    hash::sha256,
    legacy::TEST_PROFILE,
};
use kvalah_security::{EnvelopeKind, PublicIdentity, verify_envelope};
use kvalah_storage::{FileOutbox, StreamLayout};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::atomic::Ordering};

const BASE: &str = "/v2/fusion/work";
const BACKEND: &str = "torch-cpu-test";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FusionModel {
    pub directory: PathBuf,
    pub files_digest: Sha256Digest,
    pub max_context: u16,
}

pub(super) struct Lane {
    pub model: FusionModel,
    outbox: FileOutbox,
    instance: String,
}

fn invalid() -> crate::WorkerError {
    failure(
        ErrorCode::InvalidSchema,
        "invalid managed Fusion assignment",
    )
}
fn field<T: DeserializeOwned>(v: &Value) -> Result<T> {
    serde_json::from_value(v.clone()).map_err(|_| invalid())
}
fn bytes(v: &Value) -> Result<Vec<u8>> {
    serde_json::to_vec(v).map_err(|_| invalid())
}
fn canonical(v: &Value) -> Result<Vec<u8>> {
    Ok(canonical_json(&bytes(v)?, Limits::default())?)
}

impl Lane {
    pub fn open(input: &FusionModel, store: &Store) -> Result<Self> {
        if !input.directory.is_absolute()
            || !input.directory.is_dir()
            || !(2..=256).contains(&input.max_context)
        {
            return Err(failure(
                ErrorCode::SetupRequired,
                "invalid managed CPU model configuration",
            ));
        }
        let mut random = wire::random::<16>()?;
        random[6] = random[6] & 15 | 64;
        random[8] = random[8] & 63 | 128;
        let s = format!("{:032x}", u128::from_be_bytes(random));
        Ok(Self {
            model: FusionModel {
                directory: input.directory.clone(),
                files_digest: input.files_digest,
                max_context: input.max_context,
            },
            instance: format!(
                "{}-{}-{}-{}-{}",
                &s[..8],
                &s[8..12],
                &s[12..16],
                &s[16..20],
                &s[20..]
            ),
            outbox: store.training_outbox()?,
        })
    }

    pub fn heartbeat(&self, report: &mut Value, state: &State, config: &Config, ready: bool) {
        let runtime = state
            .runtime
            .as_ref()
            .filter(|r| ready && r.evidence["backend"] == BACKEND);
        report["capabilities"] = json!({"backend":BACKEND,"fusion_reliable_v1":true,"preflight_ok":runtime.is_some(),
            "preflight_max_length":self.model.max_context,"runtime_version":"kvalah-compute-sidecar/0.4.0",
            "runtime":runtime.map(|r|&r.evidence["runtime"]),
            "runtime_check":runtime.map(|r|json!({"evidence":r.evidence,"app_version":config.app_version,"checked_at":r.checked_ms})),
            "variants":[{"profile_id":TEST_PROFILE,"variant_id":"cpu-test","files_digest":self.model.files_digest}]});
        let m = &mut report["metrics"];
        m["fusion_opt_in"] = json!(1);
        m["fusion_telemetry_version"] = json!(1);
        m["fusion_masked_training"] = json!(1);
        m["fusion_cache_bytes"] = json!(config.disk_available_bytes);
        m["fusion_worker_limit_bytes"] = json!(
            config
                .policy
                .max_worker_mem_gib
                .map(|n| (n * (1u64 << 30) as f64) as u64)
        );
        m["fusion_vram_reserve_bytes"] = json!(0);
        m["fusion_temp_limit"] = json!(config.policy.temp_limit_c);
    }
}

struct Assignment {
    id: AssignmentId,
    value: Value,
    envelope: Value,
    authority: PublicIdentity,
    expert: StreamLayout,
    train: StreamLayout,
    tokens: u64,
    steps: u64,
    context: u16,
    deadline: u64,
}

fn artifact(a: &Value) -> Result<StreamLayout> {
    let layout: StreamLayout = field(
        &json!({"sha256":a["sha256"],"bytes":a["bytes"],"parts":a["parts"],"chunk_bytes":a["chunk_bytes"]}),
    )?;
    layout.validate()?;
    if layout.bytes > ARTIFACT_LIMIT {
        return Err(failure(
            ErrorCode::TooLarge,
            "artifact exceeds configured CPU Worker capacity",
        ));
    }
    Ok(layout)
}

impl Assignment {
    fn verify(w: &Worker, lane: &Lane, reply: Value) -> Result<Self> {
        let key = reply["public_key"].as_str().ok_or_else(invalid)?;
        let authority = PublicIdentity::from_spki_b64(key)?;
        let envelope = reply["task"].clone();
        let proof = verify_envelope(&bytes(&envelope)?, &authority)?;
        let f: Value = serde_json::from_slice(proof.canonical_payload()).map_err(|_| invalid())?;
        let id: AssignmentId = field(&f["id"])?;
        let _contract: Sha256Digest = field(&f["round_contract_sha256"])?;
        let runtime = w
            .state
            .lock()
            .unwrap()
            .runtime
            .as_ref()
            .map(|r| r.evidence.clone());
        let context: u16 = field(&f["max_length"])?;
        let steps: u64 = field(&f["training"]["local_steps"])?;
        let tokens: u64 = field(&f["expected_tokens"])?;
        let deadline: u64 = field(&f["round_deadline_at"])?;
        let expiry: u64 = field(&f["expires"])?;
        if proof.kind() != &EnvelopeKind::Manifest
            || f["kind"] != "worker-task"
            || f["format"] != "kvalah-expert-fusion/v1"
            || f["device"] != w.device().as_str()
            || f["worker_instance"] != lane.instance
            || f["backend"] != BACKEND
            || f["model_sha256"] != json!(lane.model.files_digest)
            || runtime.as_ref() != Some(&f["runtime_evidence"])
            || f["runtime_evidence"].is_null()
            || !(2..=lane.model.max_context).contains(&context)
            || !(1..=200).contains(&steps)
            || tokens == 0
            || expiry <= w.remote.now()
            || deadline < expiry
            || f["artifacts"].as_array().map(Vec::len) != Some(2)
        {
            return Err(failure(
                ErrorCode::ForbiddenScope,
                "Fusion assignment differs from the approved Worker, runtime or model",
            ));
        }
        let layout = |kind| -> Result<StreamLayout> {
            artifact(
                f["artifacts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|a| a["kind"] == kind)
                    .ok_or_else(invalid)?,
            )
        };
        let expert = layout("expert")?;
        let train = layout("train")?;
        if f["parent"] != json!(expert.sha256) || !f["spec"].is_object() {
            return Err(invalid());
        }
        w.store.pin_training_authority(key)?;
        Ok(Self {
            id,
            value: f,
            envelope,
            authority,
            expert,
            train,
            tokens,
            steps,
            context,
            deadline,
        })
    }

    fn url(&self, suffix: &str) -> String {
        format!("{BASE}/{}/{suffix}", self.id)
    }
}

impl Worker {
    fn training_allowed(&self) -> Result<()> {
        if self.stop.is_cancelled() || !self.fusion_consent.load(Ordering::Acquire) {
            return Err(failure(
                ErrorCode::Stopped,
                "managed training consent withdrawn",
            ));
        }
        if !self
            .state
            .lock()
            .unwrap()
            .governor
            .decide(self.moment(), Phase::Network, false, None)
            .run
        {
            return Err(failure(
                ErrorCode::Paused,
                "Governor paused managed transfer",
            ));
        }
        Ok(())
    }

    pub(super) async fn work_fusion(&self, lane: &Lane) -> Result<u64> {
        self.training_allowed()?;
        if !self.remote.training.load(Ordering::Acquire) {
            return Ok(2000);
        }
        for entry in lane.outbox.recoverable()? {
            let pending = entry.state != "accepted";
            self.deliver_fusion(lane, &entry).await?;
            if pending {
                return Ok(250);
            }
        }
        if !self
            .state
            .lock()
            .unwrap()
            .governor
            .decide(self.moment(), Phase::Admission, false, None)
            .run
        {
            self.phase("PAUSED", None);
            return Ok(1000);
        }
        let reply=self.remote.post(&format!("{BASE}/claim"),json!({"session_id":self.session()?,"consent":true,
            "backend":BACKEND,"model_sha256":lane.model.files_digest,"available_bytes":self.available_transfer(),"worker_instance":lane.instance}),
            &self.stop).await?;
        if reply["task"].is_null() {
            self.phase("IDLE", None);
            return Ok(1000);
        }
        let job = Assignment::verify(self, lane, reply)?;
        self.phase("PREPARING", Some(job.id.to_string()));
        // Queue an update before starting delivery. A failed ACK never enters the compute branch again.
        let prepared = self.prepare_fusion(lane, &job).await;
        match prepared {
            Ok(Some(entry)) => self.deliver_fusion(lane, &entry).await?,
            Ok(None) => (),
            Err(error) => {
                let reason = if error.code() == "RUNTIME_MISMATCH" {
                    "RUNTIME_MISMATCH"
                } else {
                    "RESTART_REQUIRED"
                };
                let _ = self
                    .remote
                    .post(&job.url("release"), json!({"reason":reason}), &self.stop)
                    .await;
                return Err(error);
            }
        }
        Ok(250)
    }

    async fn fusion_bytes(
        &self,
        job: &Assignment,
        layout: &StreamLayout,
        slot: &'static str,
    ) -> Result<Vec<u8>> {
        let expires: u64 = field(&job.value["expires"])?;
        let file = self
            .receive_artifact(
                layout.clone(),
                slot,
                ARTIFACT_LIMIT,
                &self.stop,
                || {
                    self.training_allowed()?;
                    let remaining = expires.saturating_sub(self.remote.now());
                    if remaining == 0 {
                        return Err(failure(
                            ErrorCode::LeaseExpired,
                            "Training download lease expired",
                        ));
                    }
                    Ok(std::time::Duration::from_millis(remaining))
                },
                |part| job.url(&format!("parts/{}", part.sha256)),
            )
            .await?;
        crate::artifact::into_small_bytes(file, layout.bytes).await
    }
}
