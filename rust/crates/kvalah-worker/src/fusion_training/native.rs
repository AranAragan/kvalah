//! Local, explicit GPU opt-in. An assignment can select only the exact recipe
//! already preflighted on this Worker. No model paths come from the wire.
use super::*;
use crate::{EvaluationSample, Runtime, wall_ms};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approved {
    pub profile_id: String,
    pub backend: Backend,
    pub tokenizer_contract_sha256: Sha256Digest,
    pub preflight: Value,
    pub reviewed_profile_sha256: Sha256Digest,
}
fn mismatch() -> crate::WorkerError {
    failure(
        ErrorCode::PreflightFailed,
        "Native training requires a matching local preflight",
    )
}
impl Approved {
    pub(crate) fn demand(&self) -> Result<(u64, u64)> {
        let a = &self.preflight["admission"];
        let positive = |key: &str| {
            a[key]
                .as_u64()
                .filter(|v| (1..=kvalah_core::MAX_SAFE_INTEGER).contains(v))
                .ok_or_else(mismatch)
        };
        match self.backend {
            Backend::Cuda => Ok((
                positive("estimated_ram_bytes")?,
                positive("estimated_vram_bytes")?,
            )),
            Backend::Mlx => Ok((positive("required_bytes")?, 0)),
            _ => Err(mismatch()),
        }
    }
    pub(crate) fn required(&self, ram: u64, vram: u64) -> Result<(u64, u64)> {
        let (local_ram, local_vram) = self.demand()?;
        Ok((ram.max(local_ram), vram.max(local_vram)))
    }

    pub(super) fn validate(&self, m: &FusionModel) -> Result<()> {
        let r = &self.preflight;
        let p = &r["profile"];
        let platform = match self.backend {
            Backend::Cuda => {
                cfg!(windows)
                    && p["variant_id"] == "cuda-nf4"
                    && p["quantization"] == "nf4-double-quant"
                    && p["cuda_device_uuid"].is_string()
            }
            Backend::Mlx => {
                cfg!(all(target_os = "macos", target_arch = "aarch64"))
                    && p["variant_id"] == "mlx-4bit"
                    && p["quantization"] == json!({"bits":4,"group_size":64,"mode":"affine"})
            }
            _ => false,
        };
        self.demand()?;
        if !platform
            || self.profile_id != "ministral3b-ffa-r8-v1"
            || r["ok"] != true
            || r["source"] != "rust_desktop_local_fusion_preflight"
            || p["model_files_digest"] != json!(m.files_digest)
            || p["context"] != m.max_context
            || p["backend"] != json!(self.backend)
            || p["expert"]["kind"] != "ffa-lora"
            || !matches!(p["training"]["optimizer"].as_str(), Some("adamw" | "sgd"))
            || p["training"]["grad_accum"] != 1
            || p["expert"]["layers"].as_array().is_none_or(Vec::is_empty)
            || !p["expert"]["rank"].is_u64()
            || field::<Sha256Digest>(&p["runtime_fingerprint"]).is_err()
            || r["profile_sha256"] != json!(self.reviewed_profile_sha256)
            || sha256(&canonical(p)?) != self.reviewed_profile_sha256
            || r["samples"].as_array().map(Vec::len) != Some(2)
            || r["samples"][0]["residency"] != "cold"
            || r["samples"][1]["residency"] != "warm"
        {
            return Err(mismatch());
        }
        Ok(())
    }

    pub(super) fn check_ready(&self, r: &Runtime, c: &Config) -> Result<()> {
        let pre = &self.preflight;
        let p = &pre["profile"];
        if r.evidence["backend"] != p["backend"]
            || r.evidence["fingerprint"] != p["runtime_fingerprint"]
            || (self.backend == Backend::Cuda
                && p["cuda_device_uuid"].as_str() != r.cuda_uuid.as_deref())
            || c.capacity.gpu_slots == 0
            || pre["admission"]["policy_revision"] != json!(c.policy.revision)
            || pre["admission"]["gpu_target_pct"] != json!(c.policy.gpu_target_pct)
            || c.policy.gpu_target_pct == 0
            || pre["recorded_at"]
                .as_u64()
                .and_then(|t| wall_ms().checked_sub(t))
                .is_none_or(|age| age >= 86_400_000)
        {
            return Err(mismatch());
        }
        Ok(())
    }

    pub(super) fn binding(&self) -> Value {
        let p = &self.preflight["profile"];
        json!({"version":"native-training/1","backend":self.backend,"runtime":p["runtime_fingerprint"],
            "model":p["model_files_digest"],"preflight_sha256":self.reviewed_profile_sha256,
            "tokenizer_contract_sha256":self.tokenizer_contract_sha256})
    }

    pub(super) fn validate_job(&self, f: &Value) -> Result<()> {
        let p = &self.preflight["profile"];
        if f["native_training"] != self.binding()
            || f["backend"] != p["backend"]
            || f["model_sha256"] != p["model_files_digest"]
            || f["runtime_evidence"]["fingerprint"] != p["runtime_fingerprint"]
            || f["tokenizer_contract_sha256"] != json!(self.tokenizer_contract_sha256)
            || f["max_length"] != p["context"]
            || f["parameter_mask"] != p["parameter_mask"]
            || canonical(&f["training"])? != canonical(&p["training"])?
            || ["kind", "rank", "alpha", "layers", "training_mode"]
                .iter()
                .any(|k| {
                    f["spec"][*k] != p["expert"][*k]
                        && f["spec"][*k]
                            .as_f64()
                            .zip(p["expert"][*k].as_f64())
                            .is_none_or(|(a, b)| a != b)
                })
            || f["requirements"]["ram"].as_u64().unwrap_or(0) == 0
            || !matches!(
                (&self.backend, f["requirements"]["vram"].as_u64()),
                (Backend::Cuda, Some(1..)) | (Backend::Mlx, Some(0))
            )
        {
            return Err(mismatch());
        }
        Ok(())
    }
}

impl Lane {
    pub(crate) fn backend_name(&self) -> &'static str {
        match self.model.native.as_ref().map(|n| &n.backend) {
            Some(Backend::Cuda) => "cuda",
            Some(Backend::Mlx) => "mlx",
            _ => BACKEND,
        }
    }
}

impl Worker {
    pub(crate) fn native_plan(&self) -> Option<&Approved> {
        self.training
            .as_ref()?
            .model
            .native
            .as_ref()
            .filter(|_| self.has_fusion_consent())
    }
    pub(crate) fn fresh_training_sample(&self, n: &Approved) -> Result<EvaluationSample> {
        let uuid = {
            let state = self.state.lock().unwrap();
            let runtime = state.runtime.as_ref().ok_or_else(mismatch)?;
            n.check_ready(runtime, &self.config)?;
            runtime.cuda_uuid.clone()
        };
        let s = EvaluationSample::read(&n.backend, uuid.as_deref(), wall_ms())?;
        s.admit(&self.config.policy, 0, 0)?;
        Ok(s)
    }
}

#[test]
fn binding_rejects_changed_owner_recipe_runtime_and_memory_class() {
    for backend in [Backend::Cuda, Backend::Mlx] {
        let h = sha256(b"model");
        let p = json!({"model_files_digest":h,"runtime_fingerprint":h,"backend":backend,"context":64,
            "expert":{"kind":"ffa-lora","rank":4,"alpha":8,"layers":[25],"training_mode":"full"},
            "training":{"optimizer":"adamw","local_steps":4,"lr":0.001,"grad_accum":1,"clip":1}});
        let mut n = Approved {
            profile_id: "ministral3b-ffa-r8-v1".into(),
            backend: backend.clone(),
            tokenizer_contract_sha256: h,
            reviewed_profile_sha256: sha256(&canonical(&p).unwrap()),
            preflight: json!({"profile":p}),
        };
        let mut job = json!({"backend":backend,"spec":p["expert"],"model_sha256":h,"runtime_evidence":{"fingerprint":h},
            "training":p["training"],"max_length":64,"tokenizer_contract_sha256":h,"native_training":n.binding(),
            "requirements":{"ram":1,"vram":u8::from(backend==Backend::Cuda)}});
        n.validate_job(&job).unwrap();
        assert!(n.demand().is_err());
        n.preflight["admission"] =
            json!({"estimated_ram_bytes":4,"estimated_vram_bytes":10,"required_bytes":8});
        assert_eq!(
            n.required(1, 0).unwrap(),
            if backend == Backend::Cuda {
                (4, 10)
            } else {
                (8, 0)
            }
        );
        assert_eq!(n.required(15, 13).unwrap(), (15, 13));
        for path in [
            "/training/lr",
            "/training/optimizer",
            "/training/local_steps",
            "/spec/rank",
            "/spec/layers",
            "/spec/alpha",
            "/runtime_evidence/fingerprint",
            "/model_sha256",
            "/max_length",
            "/tokenizer_contract_sha256",
            "/native_training/preflight_sha256",
            "/requirements/vram",
            "/backend",
        ] {
            let mut bad = job.clone();
            *bad.pointer_mut(path).unwrap() = Value::Null;
            assert!(n.validate_job(&bad).is_err(), "{path}");
        }
        job["parameter_mask"] = json!(["changed"]);
        assert!(n.validate_job(&job).is_err());
    }
}
