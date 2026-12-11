use super::*;
use kvalah_fusion::{
    aggregation::ComputeProfile,
    dataset::{MAX_PAYLOAD, Selection, select_for_evaluation},
    registry::{ExpertVersion, Registry},
};
use kvalah_protocol::dto::EvaluationMode;
use kvalah_storage::Artifact;
use std::io::{Cursor, Read};

const PROFILE: &str = "ministral3b-ffa-r8-v1";
const REPO: &str = "mistralai/Ministral-3-3B-Instruct-2512-BF16";
const REVISION: &str = "ef287ce8b4b5f858eaf679e9d6402265beb8624f";
const TOKENIZER_NAMES: [&str; 7] = [
    "tokenizer.json",
    "tokenizer_config.json",
    "special_tokens_map.json",
    "chat_template.jinja",
    "chat_template.json",
    "tekken.json",
    "tokenizer.model",
];

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationRequest {
    device_id: DeviceId,
    backend: Backend,
    evaluation_mode: EvaluationMode,
    operation: EvaluationOperation,
    split: Split,
    dataset_id: String,
    expert_id: Option<String>,
    version: Option<u64>,
}

pub(crate) struct Model {
    pub(crate) digest: Sha256Digest,
    pub(crate) provenance: String,
    pub(crate) manifest: Value,
}

pub(crate) fn model(tx: &Connection, variant: &str) -> Result<Model> {
    let raw=tx.query_row("SELECT files_digest,provenance,manifest FROM model_variants WHERE profile_id=? AND variant_id=?",
        params![PROFILE,variant],|r|Ok((r.get::<_,Option<String>>(0)?,r.get(1)?,r.get::<_,String>(2)?)))
        .optional().map_err(sql_error)?.ok_or_else(||err(ErrorCode::ModelUnverified,"registered evaluation model is missing"))?;
    Ok(Model {
        digest: raw
            .0
            .ok_or_else(|| err(ErrorCode::ModelUnverified, "model digest is unavailable"))?
            .parse()?,
        provenance: raw.1,
        manifest: decode(&raw.2)?,
    })
}

pub(super) fn schema() -> Result<Sha256Digest> {
    let tensors = ComputeProfile::Ministral3b
        .specs()
        .into_iter()
        .map(|s| (s.name, json!(s.shape)))
        .collect::<serde_json::Map<_, _>>();
    Ok(sha256(&canonical(
        &json!({"profile":PROFILE,"rank":8,"alpha":16,"schema":tensors,
        "layout":"torch:A[r,in],B[out,r];le-f32"}),
    )?))
}

pub(crate) fn official(model: &Model) -> Result<()> {
    let f = &model.manifest;
    if model.provenance != "verified"
        || f["pinned"]["source_repo"] != REPO
        || f["pinned"]["source_revision"] != REVISION
        || f["provenance_check"]["verified"] != true
        || f["provenance_check"]["repo"] != REPO
        || f["provenance_check"]["revision"] != REVISION
    {
        return Err(err(
            ErrorCode::ModelUnverified,
            "official BF16 registry proof does not match the pinned source",
        ));
    }
    Ok(())
}

pub(crate) fn conversion(model: &Model) -> Result<&Value> {
    let p = &model.manifest["local_conversion"];
    if model.provenance != "locally_attested"
        || p["format"] != "kvalah-mlx-conversion/1"
        || p["profile_id"] != PROFILE
        || p["variant_id"] != "mlx-4bit"
        || p["files_digest"] != json!(model.digest)
        || p["schema_hash"] != json!(schema()?)
        || p["source"]["status"] != "official_revision_verified"
        || p["source"]["repo"] != REPO
        || p["source"]["revision"] != REVISION
        || p["conversion"]["status"] != "local_attestation"
        || p["conversion"]["publisher_signed"] != false
        || p["conversion"]["admin_reviewed"] != true
        || p["conversion"]["quantization"] != json!({"mode":"affine","bits":4,"group_size":64})
        || !p["conversion"]["output_files"].is_array()
        || sha256(&canonical(&p["conversion"]["output_files"])?) != model.digest
    {
        return Err(err(
            ErrorCode::ModelUnverified,
            "verified local MLX attestation is required",
        ));
    }
    Ok(p)
}

fn source_tokenizer(proof: &Value) -> Option<Sha256Digest> {
    tokenizer_inventory(proof["source"]["files"].as_array()?)
}

fn official_tokenizer(model: &Model) -> Option<Sha256Digest> {
    let files = &model.manifest["file_list"];
    if sha256(&canonical(files).ok()?) != model.digest {
        return None;
    }
    tokenizer_inventory(files.as_array()?)
}

fn tokenizer_inventory(files: &[Value]) -> Option<Sha256Digest> {
    let mut bytes = Vec::new();
    for name in TOKENIZER_NAMES {
        if let Some(file) = files.iter().find(|f| f["path"] == name) {
            let hash: Sha256Digest = file["sha256"].as_str()?.parse().ok()?;
            bytes.extend_from_slice(name.as_bytes());
            bytes.push(0);
            bytes.extend_from_slice(hash.as_bytes());
        }
    }
    (!bytes.is_empty()).then(|| sha256(&bytes))
}

fn candidate(e: &ExpertVersion) -> Value {
    let inner = e
        .spec
        .tensors
        .iter()
        .find(|t| t.name.ends_with(".gate.weight"));
    json!({"sha256":e.spec.schema_sha256,"tensors":e.spec.tensors,"spec":{
        "key":e.spec.key,"kind":e.spec.kind,"layers":e.spec.layers,"rank":e.spec.rank,"alpha":e.spec.alpha,
        "intermediate":inner.and_then(|t|t.shape.first()),"training_mode":if inner.is_some_and(|t|!t.trainable){"down"}else{"full"}
    }})
}

struct Catalog {
    device: Device,
    manifest: String,
    hash: Sha256Digest,
    official: Model,
    mlx: Option<Model>,
}

fn catalog(tx: &Connection, id: &DeviceId, dataset: &str, backend: &Backend) -> Result<Catalog> {
    let device = Device::get(tx, id, false)?;
    let raw = tx
        .query_row(
            "SELECT manifest,manifest_hash FROM datasets WHERE id=?",
            [dataset],
            |r| Ok((r.get(0)?, r.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or_else(|| {
            err(
                ErrorCode::DatasetRequired,
                "choose a licensed, audited dataset",
            )
        })?;
    let official = model(tx, "cuda-nf4")?;
    let mlx = match model(tx, "mlx-4bit") {
        Ok(model) => Some(model),
        Err(e) if e.code == ErrorCode::ModelUnverified && *backend == Backend::Cuda => None,
        Err(e) => return Err(e),
    };
    Ok(Catalog {
        device,
        manifest: raw.0,
        hash: raw.1.parse()?,
        official,
        mlx,
    })
}

impl Coordinator {
    /// Resolve the same pinned model and checkpoint contract for a local
    /// evaluation. Local admission uses its own live sensors and ownership.
    pub async fn desktop_native_evaluation_plan(
        &self,
        backend: Backend,
        expert: &ExpertVersion,
        data: &Selection,
        split: Split,
    ) -> Result<Value> {
        let mlx = backend == Backend::Mlx;
        if !matches!(backend, Backend::Cuda | Backend::Mlx) {
            return Err(err(
                ErrorCode::UnsupportedProtocol,
                "choose a native evaluation backend",
            ));
        }
        let (official, conversion) = self
            .read(move |tx| {
                Ok((
                    model(tx, "cuda-nf4")?,
                    mlx.then(|| model(tx, "mlx-4bit")).transpose()?,
                ))
            })
            .await?;
        let mut plan = model_plan(
            &backend,
            &official,
            conversion.as_ref(),
            expert.spec.dataset_sha256,
            data,
            Some(expert),
        )?;
        plan["operation"] = json!("evaluate");
        plan["evaluation_mode"] = json!("paired");
        plan["split"] = json!(split);
        Ok(plan)
    }

    async fn evaluation_plan(
        &self,
        request: &EvaluationRequest,
    ) -> Result<(Value, Value, Selection, Option<ExpertVersion>)> {
        self.evaluation_ready()?;
        if !matches!(request.backend, Backend::Cuda | Backend::Mlx) {
            return Err(err(
                ErrorCode::UnsupportedProtocol,
                "choose a native evaluation backend",
            ));
        }
        let lookup = (
            request.device_id.clone(),
            request.dataset_id.clone(),
            request.backend.clone(),
        );
        let registered = self
            .read(move |tx| catalog(tx, &lookup.0, &lookup.1, &lookup.2))
            .await?;
        let manifest: Value = decode(&registered.manifest)?;
        if manifest["profile_id"] != PROFILE {
            return Err(err(
                ErrorCode::ModelUnverified,
                "dataset profile has no supported official model",
            ));
        }
        let m = manifest.clone();
        let cas = self.cas.clone();
        let hash = registered.hash;
        let split = request.split;
        let data = tokio::task::spawn_blocking(move || {
            select_for_evaluation(&m, hash, split, |shard| {
                let mut bytes = Vec::new();
                cas.open_digest(shard, MAX_PAYLOAD as u64)?
                    .read_to_end(&mut bytes)
                    .map_err(|_| err(ErrorCode::Unavailable, "evaluation data read failed"))?;
                Ok(bytes)
            })
        })
        .await
        .map_err(|_| err(ErrorCode::Unavailable, "evaluation audit stopped"))??;
        let registry = Registry::new(self.store.clone());
        let expert = if request.evaluation_mode == EvaluationMode::Bare {
            None
        } else {
            let id = request
                .expert_id
                .clone()
                .ok_or_else(|| err(ErrorCode::InvalidSchema, "choose an expert checkpoint"))?;
            let version = request
                .version
                .filter(|n| *n > 0 && *n <= MAX_SAFE_INTEGER)
                .ok_or_else(|| err(ErrorCode::InvalidSchema, "choose an exact expert revision"))?;
            Some(registry.get(id, Some(version)).await?)
        };
        let config = make_config(request, &registered, &data, expert.as_ref())?;
        Ok((config, manifest, data, expert))
    }

    async fn preferred_evaluation_part(&self, device: &DeviceId) -> Result<u64> {
        let device = device.clone();
        let at = self.now();
        self.read(move |db| {
            Ok(Device::get(db, &device, false)?
                .network_quality(at)
                .preferred_part_bytes())
        })
        .await
    }

    pub async fn preview_evaluation(&self, request: EvaluationRequest) -> Result<Value> {
        let (mut config, manifest, data, expert) = self.evaluation_plan(&request).await?;
        let preferred = self.preferred_evaluation_part(&request.device_id).await?;
        let mut artifacts = Vec::new();
        if request.operation == EvaluationOperation::Evaluate {
            let split = if request.split == Split::Test {
                "test"
            } else {
                "validation"
            };
            for (kind, bytes) in [(split, data.bytes), ("manifest", canonical(&manifest)?)] {
                let mut artifact = record_value(&StreamLayout::index_preferred(
                    &mut Cursor::new(bytes),
                    MAX_PAYLOAD as u64,
                    preferred,
                )?)?;
                artifact["kind"] = json!(kind);
                artifacts.push(artifact);
            }
        }
        if let Some(expert) = expert.as_ref() {
            let mut file = Registry::new(self.store.clone())
                .open_checkpoint(expert)
                .await?;
            if request.operation == EvaluationOperation::Evaluate {
                let layout = tokio::task::spawn_blocking(move || {
                    StreamLayout::index_preferred(&mut file, 32 << 30, preferred)
                })
                .await
                .map_err(|_| err(ErrorCode::Unavailable, "checkpoint indexing stopped"))??;
                if config["checkpoint_sha256"] != json!(layout.sha256) {
                    return Err(err(
                        ErrorCode::HashMismatch,
                        "Checkpoint differs from evaluation preview",
                    ));
                }
                let mut artifact = record_value(&layout)?;
                artifact["kind"] = json!("checkpoint");
                artifacts.push(artifact);
            }
        }
        config["artifacts"] = json!(artifacts);
        let authority = self.identity.clone();
        let clock = self.clock.clone();
        self.evaluation_write(move |db, coord| {
            let at = clock();
            let device = Device::get(coord, &request.device_id, false)?;
            let key = "00000000-0000-4000-8000-000000000000";
            config["worker_signing_key"] = json!(device.key);
            let assignment = prepare(config.clone(), &device, key, key, at)?;
            let busy = active(db, &request.device_id, at)?
                || training_busy(db, coord, &request.device_id, at)?;
            let admission = assess(db, coord, &assignment, &device, at.try_into()?, busy, None)?;
            let digest = sha256(&canonical(&config)?);
            let mut preview = config;
            preview["admission"] = record_value(&admission)?;
            preview["profile_key"] = json!(sha256(&canonical(&preview["memory_profile"])?));
            preview["contract_sha256"] = json!(digest);
            preview["format"] = json!("kvalah-fusion-evaluation-preview/1");
            preview["signature"] = json!(authority.sign(&preview)?);
            Ok(preview)
        })
        .await
    }

    pub async fn start_evaluation(&self, request: EvaluationRequest) -> Result<Value> {
        let (mut config, manifest, data, expert) = self.evaluation_plan(&request).await?;
        let preferred = self.preferred_evaluation_part(&request.device_id).await?;
        let split = request.split;
        let registry = Registry::new(self.store.clone());
        if request.operation == EvaluationOperation::Evaluate {
            let kind = if split == Split::Test {
                "test"
            } else {
                "validation"
            };
            let mut artifacts = vec![
                self.stage_evaluation_bytes(kind, data.bytes, preferred)
                    .await?,
                self.stage_evaluation_bytes("manifest", canonical(&manifest)?, preferred)
                    .await?,
            ];
            if let Some(e) = expert.as_ref() {
                let mut file = registry.open_checkpoint(e).await?;
                let layout = tokio::task::spawn_blocking(move || {
                    StreamLayout::index_preferred(&mut file, 32 << 30, preferred)
                })
                .await
                .map_err(|_| err(ErrorCode::Unavailable, "checkpoint indexing stopped"))??;
                if config["checkpoint_sha256"] != json!(layout.sha256) {
                    return Err(err(
                        ErrorCode::HashMismatch,
                        "stored checkpoint failed SHA-256 validation",
                    ));
                }
                let mut artifact = record_value(&layout)?;
                artifact["kind"] = json!("checkpoint");
                artifacts.push(artifact);
            }
            config["artifacts"] = json!(artifacts);
        } else if let Some(e) = expert.as_ref() {
            registry.open_checkpoint(e).await?;
        }
        self.enqueue_evaluation(config).await
    }

    async fn stage_evaluation_bytes(
        &self,
        kind: &str,
        bytes: Vec<u8>,
        preferred: u64,
    ) -> Result<Value> {
        let mut input = Cursor::new(bytes);
        let layout = StreamLayout::index_preferred(&mut input, MAX_PAYLOAD as u64, preferred)?;
        self.store
            .publish_fusion(
                Artifact {
                    sha256: layout.sha256,
                    bytes: layout.bytes,
                },
                input,
            )?
            .resolve()
            .await?;
        let mut artifact = record_value(&layout)?;
        artifact["kind"] = json!(kind);
        Ok(artifact)
    }

    pub(super) async fn enqueue_evaluation(&self, mut config: Value) -> Result<Value> {
        let clock = self.clock.clone();
        self.evaluation_write(move|tx,coordinator|{
            let at=clock();
            let device:DeviceId=safe(&config["device_id"])?;
            let d=Device::get(coordinator,&device,false)?;
            config["worker_signing_key"]=json!(d.key);
            let id=uuid()?;
            let contract=prepare(config.clone(),&d,&id,&id,at)?;
            let decision=assess(tx,coordinator,&contract,&d,at.try_into()?,active(tx,&device,at)?||training_busy(tx,coordinator,&device,at)?,None)?;
            if let Some(code)=decision.code{
                return Err(KvalahError::new(ErrorCode::PreflightFailed,format!("evaluation admission denied: {code}")));
            }
            tx.execute("INSERT INTO fusion_evaluation_runs_v1(id,device,config,status,created,updated) VALUES (?,?,?,'QUEUED',?,?)",
                params![id,device.as_str(),record(&config)?,at,at]).map_err(sql_error)?;
            config["id"]=json!(id);
            config["status"]=json!("QUEUED");
            config["created_at"]=json!(at);
            config["updated_at"]=json!(at);
            config["admission"]=record_value(&decision)?;
            Ok(config)
        }).await
    }

    pub async fn evaluation_evidence(&self, id: String) -> Result<Value> {
        self.evaluation_ready()?;
        let key = self.identity.public.clone();
        self.store.read(Store::Fusion,move|db|{
            let raw=db.query_row("SELECT config,status,reason,assignment,created,updated,result FROM fusion_evaluation_runs_v1 WHERE id=?",
                [&id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?,r.get::<_,Option<String>>(3)?,
                    r.get::<_,u64>(4)?,r.get::<_,u64>(5)?,r.get::<_,Option<String>>(6)?)))
                .optional().map_err(sql_error)?.ok_or_else(||err(ErrorCode::NotFound,"evaluation run not found"))?;
            let mut run:Value=decode(&raw.0)?;
            let mut statement=db.prepare("SELECT status,envelope,receipt_sha256,receipt,expiry FROM fusion_evaluation_leases_v1 WHERE run=? ORDER BY rowid").map_err(sql_error)?;
            let rows=statement.query_map([&id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?,r.get::<_,Option<String>>(3)?,r.get::<_,u64>(4)?))).map_err(sql_error)?;
            let mut attempts=Vec::new();
            for row in rows{
                let (status,envelope,digest,receipt,expiry)=row.map_err(sql_error)?;
                attempts.push(json!({"assignment":decode::<Value>(&envelope)?,"status":status,"renewable_expires_at":expiry,"receipt_sha256":digest,
                    "receipt":receipt.map(|v|decode::<Value>(&v)).transpose()?}));
            }
            let result=if run["split"]=="test"&&run["operation"]=="evaluate"{
                db.query_row("SELECT result FROM fusion_remote_test_results_v1 WHERE run=?",[&id],|r|r.get::<_,String>(0)).optional().map_err(sql_error)?
            }else{raw.6};
            run["id"]=json!(id);
            run["status"]=json!(raw.1);
            run["reason"]=json!(raw.2);
            run["assignment_id"]=json!(raw.3);
            run["created_at"]=json!(raw.4);
            run["updated_at"]=json!(raw.5);
            run["result"]=json!(result.map(|v|decode::<Value>(&v)).transpose()?);
            Ok(json!({"format":"kvalah-fusion-evaluation-evidence/1","worker_signing_key":run["worker_signing_key"],
                "coordinator_signing_key":key,"attempts":attempts,"run":run}))
        })?.resolve().await
    }
}

fn make_config(
    input: &EvaluationRequest,
    registered: &Catalog,
    data: &Selection,
    expert: Option<&ExpertVersion>,
) -> Result<Value> {
    let runtime = &registered.device.caps["runtime_check"]["evidence"];
    if registered.device.caps["fusion_reliable_v1"] != true
        || runtime["backend"] != json!(input.backend)
    {
        return Err(err(
            ErrorCode::RuntimeMismatch,
            "evaluation requires the verified Worker runtime",
        ));
    }
    let mut f = model_plan(
        &input.backend,
        &registered.official,
        registered.mlx.as_ref(),
        registered.hash,
        data,
        expert,
    )?;
    f["operation"] = json!(input.operation);
    f["device_id"] = json!(input.device_id);
    f["evaluation_mode"] = json!(input.evaluation_mode);
    f["dataset_id"] = json!(input.dataset_id);
    f["split"] = json!(input.split);
    f["runtime_evidence"] = runtime.clone();
    if input.backend == Backend::Cuda
        && let Some(binding) = registered.device.caps.get("evaluation_hardware")
    {
        f["evaluation_hardware"] = binding.clone();
    }
    if input.split == Split::Validation {
        f["validation_sha256"] = f["rows_sha256"].clone();
    }
    f["memory_profile"] = contract::memory_profile(&f, &registered.device.caps["runtime"])?;
    Ok(f)
}

fn model_plan(
    backend: &Backend,
    official_model: &Model,
    converted: Option<&Model>,
    dataset: Sha256Digest,
    data: &Selection,
    expert: Option<&ExpertVersion>,
) -> Result<Value> {
    official(official_model)?;
    let mlx = *backend == Backend::Mlx;
    let variant = if mlx { "mlx-4bit" } else { "cuda-nf4" };
    let model = if mlx {
        converted.ok_or_else(|| err(ErrorCode::ModelUnverified, "MLX registry record missing"))?
    } else {
        official_model
    };
    let local = converted.and_then(|m| conversion(m).ok());
    let mismatched = || {
        err(
            ErrorCode::DatasetInvalid,
            "checkpoint, tokenizer and pinned holdout dataset differ",
        )
    };
    let cp = if let Some(e) = expert {
        if e.spec.dataset_sha256 != dataset
            || e.spec.base.backbone_sha256 != official_model.digest
            || e.spec.base.revision != REVISION
            || e.spec.base.tokenizer_sha256 != data.tokenizer
        {
            return Err(mismatched());
        }
        Some(e.checkpoint.as_ref().ok_or_else(mismatched)?.hash)
    } else {
        let tokenizer = if mlx {
            local.and_then(source_tokenizer)
        } else {
            official_tokenizer(official_model).or_else(|| local.and_then(source_tokenizer))
        };
        if tokenizer != Some(data.tokenizer) {
            return Err(mismatched());
        }
        None
    };
    let architecture = &official_model.manifest["architecture"];
    let width = architecture["hidden_size"]
        .as_u64()
        .or_else(|| expert.map(|e| e.spec.base.width));
    let intermediate = architecture["intermediate_size"].as_u64();
    let vocab = architecture["vocab_size"].as_u64();
    let bf16 = official_model.manifest["total_bytes"]
        .as_u64()
        .or_else(|| expert.and_then(|e| e.spec.base.parameters.checked_mul(2)));
    let (model_bytes, attestation) = if mlx {
        let p = conversion(model)?;
        let files = p["conversion"]["output_files"]
            .as_array()
            .expect("checked conversion metadata");
        let size = files
            .iter()
            .try_fold(0_u64, |sum, file| sum.checked_add(file["size"].as_u64()?));
        let attestation: Sha256Digest = safe(&p["conversion"]["manifest_sha256"])?;
        (size, Some(attestation))
    } else {
        (bf16.map(|n| (n as f64 * 0.43).ceil() as u64), None)
    };
    if [model_bytes, width, intermediate, vocab]
        .iter()
        .any(|value| !value.is_some_and(|n| (1..=MAX_SAFE_INTEGER).contains(&n)))
    {
        return Err(err(
            ErrorCode::ModelUnverified,
            "verified evaluation model dimensions missing",
        ));
    }
    let rows = sha256(&data.bytes);
    Ok(json!({"backend":backend,
        "model_variant":variant,"model_sha256":model.digest,"source_revision":REVISION,"source_repo":REPO,
        "quantization":if mlx{"mlx-affine-4bit-g64"}else{"cuda-nf4"},
        "model_provenance":{"model_sha256":model.digest,"source_revision":REVISION,"official_source_verified":true,
            "official_model_sha256":official_model.digest,"source_repo":REPO,"conversion":if mlx{"local_attestation"}else{"runtime_quantization"},
            "attestation_sha256":attestation},
        "expert_id":expert.map(|e|&e.id),
        "expert_version":expert.map(|e|e.version),"dataset_manifest_sha256":dataset,
        "checkpoint_sha256":cp,"rows_sha256":rows,
        "expected_rows":data.rows,"expected_supervised_tokens":data.tokens,"context":data.context,"adapter_schema":expert.map(candidate),
        "footprint":{"model_bytes":model_bytes,"width":width,"intermediate":intermediate,"vocab":vocab,"adapter_bytes":expert.map_or(0,|e|e.spec.bytes)},
        "artifacts":[]}))
}
