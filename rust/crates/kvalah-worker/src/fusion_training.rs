//! Managed Expert Training over the enrolled Coordinator connection. The numerical
//! executor is the existing Python Sidecar; model selection and consent are local.
mod delivery;
mod native;
use kvalah_protocol::dto::Backend;
mod run;

use crate::{Config, Result, State, Worker, failure, task::ARTIFACT_LIMIT, wire};
use kvalah_core::{AssignmentId, ErrorCode, Sha256Digest};
use kvalah_governor::Phase;
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    hash::sha256,
    legacy::TEST_PROFILE,
};
use kvalah_scheduler::Workload;
use kvalah_security::{EnvelopeKind, PublicIdentity, verify_envelope};
use kvalah_storage::{FileOutbox, OutboxEntry, StreamLayout};
use kvalah_transport::CancellationToken;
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
    /// Explicit local evidence, never filled by a Coordinator.
    #[serde(default)]
    pub native: Option<native::Approved>,
}

impl FusionModel {
    /// Check a local opt-in before persisting it. Repeated on Worker open.
    pub fn verify_native_profile(&self) -> Result<()> {
        if !(2..=256).contains(&self.max_context)
            || !self.directory.is_absolute()
            || !self.directory.is_dir()
        {
            return Err(invalid());
        }
        self.native.as_ref().ok_or_else(invalid)?.validate(self)
    }
}
pub(super) struct Lane {
    pub model: FusionModel,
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
    pub fn open(input: &FusionModel) -> Result<Self> {
        if !input.directory.is_absolute()
            || !input.directory.is_dir()
            || !(2..=256).contains(&input.max_context)
        {
            return Err(failure(
                ErrorCode::SetupRequired,
                "invalid managed model configuration",
            ));
        }
        if let Some(n) = &input.native {
            n.validate(input)?;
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
                native: input.native.clone(),
            },
            instance: format!(
                "{}-{}-{}-{}-{}",
                &s[..8],
                &s[8..12],
                &s[12..16],
                &s[16..20],
                &s[20..]
            ),
        })
    }

    pub fn heartbeat(
        &self,
        report: &mut Value,
        state: &State,
        config: &Config,
        ready: bool,
        sample: Option<&crate::EvaluationSample>,
        fenced: bool,
    ) {
        if let Some(native) = &self.model.native {
            report["runtime_version"] = Value::Null;
            let runtime = state
                .runtime
                .as_ref()
                .filter(|r| ready && fenced && native.check_ready(r, config).is_ok());
            report["capabilities"] =
                json!({"backend":native.backend,"preflight_ok":false,"fusion_reliable_v1":false});
            let (Some(r), Some(s)) = (runtime, sample) else {
                return;
            };
            let Ok((ram, vram)) = native.demand() else {
                return;
            };
            let Some(version) = r.evidence["runtime"]["sidecar"]
                .as_str()
                .filter(|v| !v.is_empty())
            else {
                return;
            };
            report["runtime_version"] = json!(format!("kvalah-compute-sidecar/{version}"));
            if s.admit(&config.policy, ram, vram).is_err() {
                return;
            }
            let profile = &native.preflight["profile"];
            report["capabilities"] = json!({"backend":native.backend,"preflight_ok":true,"fusion_reliable_v1":true,
              "runtime":r.evidence["runtime"],"preflight_max_length":self.model.max_context,"runtime_version":report["runtime_version"],
              "preflight_sha256":native.reviewed_profile_sha256,"preflight_recorded_at":native.preflight["recorded_at"],
              "runtime_check":{"evidence":r.evidence,"app_version":config.app_version,"checked_at":r.checked_ms},
              "variants":[{"profile_id":native.profile_id,"variant_id":profile["variant_id"],"files_digest":self.model.files_digest}],
              "unified_memory":native.backend==Backend::Mlx});
            if native.backend == Backend::Mlx {
                report["capabilities"]["precision"] = json!(r.mlx_training_precision);
            }
            let m = &mut report["metrics"];
            if let (Some(dst), Some(src)) = (
                m.as_object_mut(),
                s.metrics(&config.policy, crate::wall_ms()).as_object(),
            ) {
                dst.extend(src.clone());
            }
            m["fusion_opt_in"] = json!(1);
            m["fusion_telemetry_version"] = json!(1);
            m["fusion_masked_training"] = json!(1);
            m["fusion_cache_bytes"] = json!(config.disk_available_bytes);
            m["fusion_temp_limit"] = json!(config.policy.temp_limit_c);
            // The Coordinator measures transit from the signed timestamp.
            // The sender cannot observe the future receive time.
            return;
        }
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
        if lane.model.native.is_some()
            && authority.digest()
                != PublicIdentity::from_spki_b64(&w.link.coordinator_key)?.digest()
        {
            return Err(failure(
                ErrorCode::BadSignature,
                "training authority differs from enrollment",
            ));
        }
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
            || f["backend"] != lane.backend_name()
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
        if let Some(n) = &lane.model.native {
            n.validate_job(&f)?;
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
        // Legacy full-expert Node assignments omit a separate result size.
        // Their signed parent layout describes the complete tensor set.
        let declared: Option<u64> = field(&f["result_bytes"])?;
        let spec_bytes: Option<u64> = field(&f["spec"]["bytes"])?;
        let result_bytes = declared.or(spec_bytes).unwrap_or(expert.bytes);
        if !(1..=ARTIFACT_LIMIT).contains(&result_bytes) {
            return Err(failure(
                ErrorCode::TooLarge,
                "Fusion result exceeds this Worker's durable delivery contract",
            ));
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
    fn managed_outbox(&self) -> Result<&FileOutbox> {
        self.training_outbox.as_ref().ok_or_else(|| {
            failure(
                ErrorCode::ForbiddenScope,
                "managed delivery is outside this profile",
            )
        })
    }

    fn training_allowed(&self) -> Result<()> {
        if self.stop.is_cancelled() || !self.has_fusion_consent() {
            return Err(failure(
                ErrorCode::Stopped,
                "managed training consent withdrawn",
            ));
        }
        self.allow_transfer(0)
    }

    pub(super) async fn drain_fusion(&self) -> Result<bool> {
        if !self.has_fusion_consent()
            || !self.remote.training.load(Ordering::Acquire)
            || !self.snapshot().delivery_ready
        {
            return Ok(false);
        }
        let stop = self.fusion_stop()?;
        let outbox = self.managed_outbox()?;
        let mut entries = outbox.recoverable()?;
        if entries.is_empty() {
            return Ok(false);
        }
        let _slot = self.transfer_slot(&stop).await?;
        entries.sort_by_key(|entry| entry.state == "accepted");
        let delivery = async {
            for entry in entries {
                self.deliver_reserved(outbox, &entry, &stop).await?;
                if entry.state != "accepted" {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        let result = self.fenced(Workload::ModelTransfer, delivery).await;
        self.phase("IDLE", None);
        // If execution ownership is busy, leave the record intact and retry.
        Ok(result?.unwrap_or(true))
    }

    async fn deliver_reserved(
        &self,
        outbox: &FileOutbox,
        entry: &OutboxEntry,
        stop: &CancellationToken,
    ) -> Result<()> {
        // Already journaled, with at most one legacy 4 MiB part in flight.
        let buffer = (8 << 20) + 4 * entry.bytes.min(4 << 20);
        let job = entry.key.to_string();
        self.with_delivery_permit(&job, buffer, self.deliver_fusion(outbox, entry, stop))
            .await
    }

    pub(super) async fn work_fusion(&self, lane: &Lane) -> Result<u64> {
        let stop = self.fusion_stop()?;
        self.training_allowed()?;
        if !self.remote.training.load(Ordering::Acquire) {
            return Ok(2000);
        }
        // A failed delivery may leave the previous lease claimable. Replay
        // the journal before this lane can invoke the optimizer again.
        if !self.managed_outbox()?.pending()?.is_empty() {
            return Ok(500);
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
        let mut claim = json!({"session_id":self.session()?,"consent":true,
            "backend":lane.backend_name(),"model_sha256":lane.model.files_digest,"available_bytes":self.available_transfer(),"worker_instance":lane.instance});
        if let Some(n) = &lane.model.native {
            n.check_ready(
                self.state
                    .lock()
                    .unwrap()
                    .runtime
                    .as_ref()
                    .ok_or_else(invalid)?,
                &self.config,
            )?;
            let (ram, vram) = n.demand()?;
            self.fresh_training_sample(n)?
                .admit(&self.config.policy, ram, vram)?;
            claim["native_training"] = n.binding();
        }
        let reply = self
            .remote
            .post(&format!("{BASE}/claim"), claim, &stop)
            .await?;
        if reply["task"].is_null() {
            self.phase("IDLE", None);
            return Ok(1000);
        }
        let job = Assignment::verify(self, lane, reply)?;
        self.phase("PREPARING", Some(job.id.to_string()));
        // Queue an update before starting delivery. A failed ACK never enters the compute branch again.
        let prepared = self.prepare_fusion(lane, &job, &stop).await;
        match prepared {
            Ok(_) => (),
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
        stop: &kvalah_transport::CancellationToken,
        remaining: impl Fn() -> Result<std::time::Duration>,
    ) -> Result<Vec<u8>> {
        let file = self
            .receive_artifact(
                layout.clone(),
                slot,
                ARTIFACT_LIMIT,
                stop,
                || {
                    self.training_allowed()?;
                    remaining()
                },
                |part| job.url(&format!("parts/{}", part.sha256)),
            )
            .await?;
        crate::artifact::into_small_bytes(file, layout.bytes).await
    }
}
