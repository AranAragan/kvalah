//! Bounded local administrative views used by the native laboratory Desktop.
use crate::{Coordinator, ErrorCode, Result, Store, decode, err, evaluation, sql_error};
use evaluation::{control::Control, exists};
use kvalah_core::{DeviceId, Sha256Digest, Timestamp};
use kvalah_fusion::{
    composition::{Composition, CompositionRegistry, Recipe},
    registry::Registry,
};
use kvalah_scheduler::{NetworkQuality, NetworkUse};
use kvalah_security::PublicIdentity;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;

fn network_advice(link: &Value, heartbeat_age: Option<u64>) -> Value {
    if !link.is_object() {
        return Value::Null;
    }
    let number = |key| link[key].as_u64();
    let quality = NetworkQuality {
        age_ms: heartbeat_age.unwrap_or(u64::MAX),
        samples: number("rtt_samples").unwrap_or(0) as usize,
        rtt_p95_ms: number("rtt_p95_ms"),
        rtt_p99_ms: number("rtt_p99_ms"),
        jitter_p95_ms: number("jitter_p95_ms"),
        goodput_bytes_s: number("goodput_bytes_s"),
        interrupted: number("interrupted_requests").unwrap_or(0),
        retries: number("retried_requests").unwrap_or(0),
        parts: number("successful_parts").unwrap_or(0),
        recovery_ms: number("last_recovery_ms"),
    };
    const REFERENCE: u64 = 32 << 20;
    json!({
        "source":"worker_signed_coordinator_https","heartbeat_age_ms":heartbeat_age,
        "observations":link,"reference_transfer_bytes":REFERENCE,
        "reference_fit":{
            "rpc_if_same_path":quality.estimate(NetworkUse::DistributedInference, 0, 0),
            "local_training_cached":quality.estimate(NetworkUse::LocalTraining, 0, 0),
            "distributed_training":quality.estimate(NetworkUse::DistributedTraining, REFERENCE, 300_000),
            "evaluation":quality.estimate(NetworkUse::Evaluation, REFERENCE, 300_000),
            "background_transfer":quality.estimate(NetworkUse::BackgroundTransfer, REFERENCE, 1_800_000)
        }
    })
}

fn rows(
    db: &Connection,
    sql: &'static str,
    bind: impl rusqlite::Params,
    map: impl FnMut(&Row<'_>) -> rusqlite::Result<Value>,
) -> Result<Vec<Value>> {
    let mut statement = db.prepare(sql).map_err(sql_error)?;
    statement
        .query_map(bind, map)
        .map_err(sql_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql_error)
}

impl Coordinator {
    pub async fn desktop_restore_compositions(
        &self,
    ) -> Result<kvalah_fusion::composition::jobs::Queue> {
        kvalah_fusion::composition::jobs::Queue::restore(self.store.clone()).await
    }

    pub fn desktop_compositions(&self) -> CompositionRegistry {
        CompositionRegistry::new(self.store.clone())
    }

    pub async fn desktop_put_composition_parameter(
        &self,
        bytes: Vec<u8>,
        digest: Sha256Digest,
    ) -> Result<()> {
        if bytes.is_empty() || bytes.len() > 64 << 20 || crate::sha256(&bytes) != digest {
            return Err(err(
                ErrorCode::HashMismatch,
                "Composition parameter artifact differs from the Sidecar result",
            ));
        }
        self.store
            .publish_fusion(
                kvalah_storage::Artifact {
                    sha256: digest,
                    bytes: bytes.len() as u64,
                },
                std::io::Cursor::new(bytes),
            )?
            .resolve()
            .await
            .map(|_| ())
    }

    pub async fn desktop_composition_parameter(
        &self,
        digest: Sha256Digest,
    ) -> Result<std::fs::File> {
        self.store
            .fusion_cas()?
            .resolve()
            .await?
            .open_digest(digest, 64 << 20)
    }
    pub async fn desktop_export_expert(
        &self,
        id: String,
        version: u64,
    ) -> Result<(Value, std::fs::File)> {
        let signer = self.identity.clone();
        self.desktop_experts()
            .export(id, version, |manifest| signer.sign(manifest))
            .await
    }

    pub async fn desktop_record_expert_measurement(
        &self,
        id: String,
        version: u64,
        split: kvalah_fusion::evaluation::Split,
        binding: Value,
        mut measurement: Value,
    ) -> Result<Value> {
        let expert = self
            .desktop_experts()
            .get(id.clone(), Some(version))
            .await?;
        let cp = expert
            .checkpoint
            .as_ref()
            .ok_or_else(|| err(ErrorCode::Conflict, "Expert has no checkpoint"))?;
        let checkpoint = cp.hash.to_string();
        let backbone = expert.spec.base.backbone_sha256;
        let measured_model = if measurement["backend"] == "mlx" {
            self.read(move |db| {
                let source = evaluation::provision::model(db, "cuda-nf4")?;
                let converted = evaluation::provision::model(db, "mlx-4bit")?;
                evaluation::provision::official(&source)?;
                evaluation::provision::conversion(&converted)?;
                if source.digest != backbone {
                    return Err(err(
                        ErrorCode::ModelUnverified,
                        "MLX source differs from the expert backbone",
                    ));
                }
                Ok(converted.digest)
            })
            .await?
        } else {
            backbone
        };
        if measurement["checkpoint_sha256"] != checkpoint
            || binding["checkpoint_sha256"] != checkpoint
            || binding["dataset_manifest_sha256"] != json!(expert.spec.dataset_sha256)
            || binding["model_sha256"] != json!(measured_model)
            || measurement["model_sha256"] != binding["model_sha256"]
            || binding["expected_tokens"] != measurement["tokens"]
            || !measurement["tokens"].as_u64().is_some_and(|n| n > 0)
            || !measurement["nll"]
                .as_f64()
                .is_some_and(|n| n.is_finite() && n > 0.)
        {
            return Err(err(
                ErrorCode::HashMismatch,
                "Measurement differs from the immutable expert contract",
            ));
        }
        let at = self.now();
        let signer = self.identity.clone();
        self.store.transaction(Store::Fusion,move|db|{
            let stored:String=db.query_row("SELECT hash FROM checkpoints WHERE expert=? AND version=?",params![id,version],|r|r.get(0)).map_err(sql_error)?;
            if stored!=checkpoint{return Err(err(ErrorCode::Stale,"Expert checkpoint changed during measurement"));}
            let canonical=crate::canonical;
            let sha=crate::sha256;
            let record=crate::record;
            if split==kvalah_fusion::evaluation::Split::Test{
                let assignment=json!({"manifest":binding,"signature":signer.sign(&binding)?});
                let receipt=json!({"format":"kvalah-expert-fusion/v1","kind":"local-evaluation-receipt","assignment_sha256":sha(&canonical(&assignment)?),
                    "split":"test","measurement":measurement});
                let document=json!({"format":"kvalah-fusion-local-test-evidence/1","identity_scope":"rust-coordinator",
                    "coordinator_signing_key":signer.public,"assignment":assignment,
                    "receipt":{"manifest":receipt,"signature":signer.sign(&receipt)?}});
                let hash=sha(&canonical(&document)?);
                db.execute("INSERT OR IGNORE INTO settings(key,value) VALUES('kvalah_rust_signing_public',?)",[&signer.public]).map_err(sql_error)?;
                let key:String=db.query_row("SELECT value FROM settings WHERE key='kvalah_rust_signing_public'",[],|r|r.get(0)).map_err(sql_error)?;
                if key!=signer.public{return Err(err(ErrorCode::BadSignature,"Laboratory signing identity changed"));}
                db.execute("INSERT OR IGNORE INTO fusion_expert_test_measurements_v1 VALUES(?,?,?,?,?)",
                    params![hash.to_string(),id,version,record(&document)?,at]).map_err(sql_error)?;
                measurement["id"]=json!(hash);
            } else {
                let proof=json!({"binding":binding,"measurement":measurement});
                measurement["coordinator_signature"]=json!(signer.sign(&proof)?);
                let hash=sha(&canonical(&json!({"id":id,"version":version,"measurement":measurement}))?);
                db.execute("INSERT OR IGNORE INTO expert_measurements_v1 VALUES(?,?,?,?,?)",
                    params![hash.to_string(),id,version,record(&measurement)?,at]).map_err(sql_error)?;
            }
            Ok(measurement)
        })?.resolve().await
    }

    pub async fn desktop_fusion_inputs(&self, tokenizer: Option<String>) -> Result<Value> {
        let datasets=self.read(move|db|rows(db,"SELECT id,manifest_hash,manifest FROM datasets ORDER BY created_at DESC,id LIMIT 256",[],|r|{
            let data=decode::<Value>(&r.get::<_,String>(2)?).unwrap_or_default();
            Ok(json!({"id":r.get::<_,String>(0)?,"manifest_hash":r.get::<_,String>(1)?,"tokenizer_hash":data["tokenizer_hash"],
                "group_audited":data["group_audit"].is_object(),"license":data["license"],"max_length":data["max_length"],
                "split_counts":data["split_counts"],"tokens_by_split":data["tokens_by_split"],"profile_id":data["profile_id"],
                "compatible":tokenizer.as_deref().is_some_and(|t|data["tokenizer_hash"]==t)}))
        })).await?;
        self.store.read(Store::Fusion,move|db|{
            let training=if exists(db,"runs")?{rows(db,"SELECT id,expert,status,config,created,failure FROM runs ORDER BY created DESC LIMIT 128",[],|r|{
                Ok(json!({"id":r.get::<_,String>(0)?,"expert_id":r.get::<_,String>(1)?,"status":r.get::<_,String>(2)?,
                    "config":decode::<Value>(&r.get::<_,String>(3)?).unwrap_or_default(),"created":r.get::<_,u64>(4)?,"failure":r.get::<_,Option<String>>(5)?}))
            })?}else{Vec::new()};
            let calibrations=if exists(db,"fusion_memory_calibrations_v1")?{rows(db,"SELECT id,profile_key,device,record,expires,trusted_at FROM fusion_memory_calibrations_v1 ORDER BY rowid DESC LIMIT 128",[],|r|{
                Ok(json!({"id":r.get::<_,String>(0)?,"profile_key":r.get::<_,String>(1)?,"device_id":r.get::<_,String>(2)?,
                    "record":decode::<Value>(&r.get::<_,String>(3)?).unwrap_or_default(),"expires":r.get::<_,u64>(4)?,"trusted_at":r.get::<_,Option<u64>>(5)?}))
            })?}else{Vec::new()};
            Ok(json!({"datasets":datasets.into_iter().filter(|d|d["compatible"]==true&&d["group_audited"]==true).collect::<Vec<_>>(),
                "runs":training,"memory_calibrations":calibrations,"memory_profiles":[],"local_memory_profiles":[],"composition_runs":[]}))
        })?.resolve().await
    }

    pub async fn desktop_dataset_id_for(&self, digest: Sha256Digest) -> Result<String> {
        self.read(move |db| {
            db.query_row(
                "SELECT id FROM datasets WHERE manifest_hash=? ORDER BY id LIMIT 1",
                [digest.to_string()],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_error)?
            .ok_or_else(|| {
                err(
                    ErrorCode::DatasetRequired,
                    "The pinned dataset is unavailable",
                )
            })
        })
        .await
    }

    pub async fn desktop_register_device_variant(
        &self,
        device: DeviceId,
        profile: String,
        variant: String,
    ) -> Result<Value> {
        let now = self.now();
        self.write(move |db| {
            let worker = db
                .query_row(
                    "SELECT state,last_heartbeat,capabilities FROM devices WHERE id=?",
                    [device.as_str()],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<u64>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(sql_error)?
                .ok_or_else(|| err(ErrorCode::NotFound, "registered Worker not found"))?;
            if worker.0 != "active"
                || worker
                    .1
                    .and_then(|at| now.checked_sub(at))
                    .is_none_or(|age| age > 30_000)
            {
                return Err(err(
                    ErrorCode::Stale,
                    "model measurement needs a fresh active Worker",
                ));
            }
            let caps: Value = decode(worker.2.as_deref().unwrap_or("null"))?;
            let hash: Sha256Digest = caps["variants"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|v| v["profile_id"] == profile && v["variant_id"] == variant)
                .and_then(|v| v["files_digest"].as_str())
                .ok_or_else(|| err(ErrorCode::NotFound, "Worker did not report this variant"))?
                .parse()?;
            put_variant(
                db,
                now,
                &profile,
                &variant,
                hash,
                "unverified",
                json!({"reported_by":device}),
            )
        })
        .await
    }

    /// Callers are trusted native controllers. HTTP clients cannot assert provenance directly.
    pub async fn desktop_register_variant(
        &self,
        profile: String,
        variant: String,
        hash: Sha256Digest,
        provenance: String,
        manifest: Value,
    ) -> Result<Value> {
        let now = self.now();
        let checked = evaluation::provision::Model {
            digest: hash,
            provenance: provenance.clone(),
            manifest,
        };
        if provenance == "verified" && variant == "cuda-nf4" {
            evaluation::provision::official(&checked)?;
        }
        if provenance == "locally_attested" {
            evaluation::provision::conversion(&checked)?;
        }
        self.write(move |db| {
            put_variant(
                db,
                now,
                &profile,
                &variant,
                hash,
                &provenance,
                checked.manifest,
            )
        })
        .await
    }

    pub fn desktop_experts(&self) -> Registry {
        Registry::new(self.store.clone())
    }

    pub async fn desktop_assemble(&self, recipe: Recipe) -> Result<Composition> {
        let identity = self.identity.clone();
        CompositionRegistry::new(self.store.clone())
            .assemble(recipe, Timestamp::try_from(self.now())?, move |manifest| {
                identity.sign(manifest)
            })
            .await
    }

    pub async fn desktop_publish(&self, hash: Sha256Digest) -> Result<Composition> {
        let public = PublicIdentity::from_spki_b64(&self.identity.public)?;
        CompositionRegistry::new(self.store.clone())
            .publish(hash, public, Timestamp::try_from(self.now())?)
            .await
    }

    pub async fn desktop_rollback(&self, hash: Sha256Digest) -> Result<Composition> {
        let public = PublicIdentity::from_spki_b64(&self.identity.public)?;
        CompositionRegistry::new(self.store.clone())
            .rollback(hash, public)
            .await
    }

    pub async fn desktop_open_publication(
        &self,
        model: kvalah_core::Sha256Digest,
        max_experts: usize,
        max_artifact_bytes: u64,
    ) -> Result<kvalah_fusion::composition::PublishedInputs> {
        let public = kvalah_security::PublicIdentity::from_spki_b64(&self.identity.public)?;
        kvalah_fusion::composition::CompositionRegistry::new(self.store.clone())
            .open_published_bounded(public, model, max_experts, max_artifact_bytes)
            .await
    }

    pub async fn desktop_catalog(&self) -> Result<Value> {
        let now = self.now();
        self.read(move |db| {
            let devices = rows(
                db,
                "SELECT id,alias,state,last_heartbeat,accepted_count,runtime_version,metrics FROM devices ORDER BY created_at DESC,id LIMIT 256",
                [],
                |r| {
                    let heartbeat = r.get::<_, Option<u64>>(3)?;
                    let age = heartbeat.and_then(|stamp| now.checked_sub(stamp));
                    let stored = r.get::<_, Option<String>>(6)?;
                    let metrics: Value = stored.as_deref().and_then(|v| serde_json::from_str(v).ok()).unwrap_or(Value::Null);
                    let network = network_advice(&metrics["network_link"], age);
                    Ok(json!({
                        "id":r.get::<_,String>(0)?,"alias":r.get::<_,String>(1)?,
                        "state":r.get::<_,String>(2)?,"last_heartbeat":heartbeat,
                        "accepted_count":r.get::<_,u64>(4)?,"runtime_version":r.get::<_,Option<String>>(5)?,
                        "online":age.is_some_and(|ms|ms<=30_000),"heartbeat_age_ms":age,"network":network
                    }))
                },
            )?;
            let experiments = rows(
                db,
                "SELECT id,run_id,name,state,created_at,current_round,blocker FROM experiments ORDER BY created_at DESC,id LIMIT 20",
                [],
                |r| {
                    Ok(json!({
                        "id":r.get::<_,String>(0)?,"run_id":r.get::<_,String>(1)?,
                        "name":r.get::<_,String>(2)?,"state":r.get::<_,String>(3)?,
                        "created_at":r.get::<_,u64>(4)?,"current_round":r.get::<_,u64>(5)?,
                        "blocker":r.get::<_,Option<String>>(6)?
                    }))
                },
            )?;
            let variants = rows(
                db,
                "SELECT profile_id,variant_id,files_digest,provenance FROM model_variants ORDER BY profile_id,variant_id LIMIT 256",
                [],
                |r| {
                    Ok(json!({
                        "profile_id":r.get::<_,String>(0)?,"variant_id":r.get::<_,String>(1)?,
                        "files_digest":r.get::<_,Option<String>>(2)?,"provenance":r.get::<_,String>(3)?
                    }))
                },
            )?;
            let datasets = rows(
                db,
                "SELECT id,manifest_hash,manifest FROM datasets ORDER BY created_at DESC,id LIMIT 256",
                [],
                |r| {
                    let manifest=r.get::<_,String>(2)?;
                    let data=decode::<Value>(&manifest).unwrap_or_default();
                    Ok(json!({"id":r.get::<_,String>(0)?,"manifest_hash":r.get::<_,String>(1)?,
                        "synthetic":data["synthetic"],"split_counts":data["split_counts"],
                        "license":data["license"],"status":data["status"],"max_length":data["max_length"]}))
                },
            )?;
            Ok(json!({"devices":devices,"experiments":experiments,"variants":variants,"datasets":datasets}))
        })
        .await
    }

    pub async fn desktop_events(&self, after: u64, tail: bool) -> Result<Vec<Value>> {
        self.read(move |db| {
            fn event(r: &Row<'_>) -> rusqlite::Result<Value> {
                Ok(json!({
                    "seq":r.get::<_,u64>(0)?,"ts":r.get::<_,u64>(1)?,
                    "severity":r.get::<_,String>(2)?,"code":r.get::<_,String>(3)?,
                    "experiment_id":r.get::<_,Option<String>>(4)?,"device_id":r.get::<_,Option<String>>(5)?
                }))
            }
            if tail {
                rows(db, "SELECT seq,ts,severity,code,experiment_id,device_id FROM events ORDER BY seq DESC LIMIT 200", [], event)
            } else {
                rows(db, "SELECT seq,ts,severity,code,experiment_id,device_id FROM events WHERE seq>? ORDER BY seq LIMIT 200", [after], event)
            }
        })
        .await
    }

    pub async fn desktop_rounds(&self, experiment_id: String) -> Result<Vec<Value>> {
        self.read(move |db| {
            rows(
                db,
                "SELECT idx,attempt,state,opened_at,deadline_at,committed_at,checkpoint_hash,blocker FROM rounds WHERE experiment_id=? ORDER BY idx,attempt LIMIT 256",
                [experiment_id],
                |r| {
                    Ok(json!({
                        "idx":r.get::<_,u64>(0)?,"attempt":r.get::<_,u64>(1)?,"state":r.get::<_,String>(2)?,
                        "opened_at":r.get::<_,u64>(3)?,"deadline_at":r.get::<_,u64>(4)?,
                        "committed_at":r.get::<_,Option<u64>>(5)?,"checkpoint_hash":r.get::<_,Option<String>>(6)?,
                        "blocker":r.get::<_,Option<String>>(7)?
                    }))
                },
            )
        })
        .await
    }

    pub async fn desktop_evaluations(&self) -> Result<Value> {
        self.store
            .read(Store::Fusion, move |db| {
                if !exists(db, "fusion_evaluation_runs_v1")? {
                    return Ok(json!({"runs":[],"calibrations":[]}));
                }
                let runs = rows(
                    db,
                    "SELECT id,device,status,created,updated,reason,result FROM fusion_evaluation_runs_v1 ORDER BY created DESC,id LIMIT 128",
                    [],
                    |r| {
                        Ok(json!({
                            "id":r.get::<_,String>(0)?,"device":r.get::<_,String>(1)?,"status":r.get::<_,String>(2)?,
                            "created":r.get::<_,u64>(3)?,"updated":r.get::<_,u64>(4)?,"reason":r.get::<_,Option<String>>(5)?,
                            "result":r.get::<_,Option<String>>(6)?.as_deref().and_then(|value|decode::<Value>(value).ok())
                        }))
                    },
                )?;
                let calibrations = rows(
                    db,
                    "SELECT id,profile_key,device,created,trusted_at,assignment FROM fusion_evaluation_calibrations_v1 ORDER BY created DESC,id LIMIT 128",
                    [],
                    |r| {
                        Ok(json!({
                            "id":r.get::<_,String>(0)?,"profile_key":r.get::<_,String>(1)?,
                            "device":r.get::<_,String>(2)?,"created":r.get::<_,u64>(3)?,
                            "trusted_at":r.get::<_,Option<u64>>(4)?,"assignment":r.get::<_,String>(5)?
                        }))
                    },
                )?;
                Ok(json!({"runs":runs,"calibrations":calibrations}))
            })?
            .resolve()
            .await
    }

    pub async fn desktop_fusion_catalog(&self) -> Result<Value> {
        self.store.read(Store::Fusion, move |db| {
            if !exists(db,"experts")?{
                return Ok(json!({"experts":[],"models":[],"active":null,"research_capabilities":[]}));
            }
            let experts=rows(db,"SELECT id,spec,status,version FROM experts ORDER BY id LIMIT 128",[],|r|{
                let spec=r.get::<_,String>(1)?;
                let parsed=decode::<Value>(&spec).unwrap_or_default();
                Ok(json!({"id":r.get::<_,String>(0)?,"spec":parsed,
                    "key":parsed["key"],"name":parsed["name"],"domain":parsed["domain"],"kind":parsed["kind"],
                    "training":parsed["training"],"base":parsed["base"],"layers":parsed["layers"],
                    "status":r.get::<_,String>(2)?,"version":r.get::<_,u64>(3)?}))
            })?;
            let models=rows(db,"SELECT hash,status,parent,created FROM compositions ORDER BY created DESC,hash LIMIT 128",[],|r|{
                Ok(json!({"hash":r.get::<_,String>(0)?,"status":r.get::<_,String>(1)?,
                    "parent":r.get::<_,Option<String>>(2)?,"created":r.get::<_,u64>(3)?}))
            })?;
            let active=db.query_row("SELECT value FROM settings WHERE key='active'",[],|r|r.get::<_,String>(0))
                .optional().map_err(sql_error)?;
            Ok(json!({"experts":experts,"models":models,"active":active,"research_capabilities":[]}))
        })?.resolve().await
    }

    pub async fn cancel_desktop_evaluation(&self, id: String) -> Result<Value> {
        if !crate::api::uuid(&id) {
            return Err(err(ErrorCode::InvalidSchema, "invalid evaluation run"));
        }
        if !self.evaluation_enabled.load(Ordering::Acquire) {
            return Err(err(
                ErrorCode::NotFound,
                "evaluation protocol is not configured",
            ));
        }
        let now = self.now();
        self.store
            .transaction(Store::Fusion, move |db| {
                let row = db.query_row(
                    "SELECT status,assignment FROM fusion_evaluation_runs_v1 WHERE id=?",
                    [&id],
                    |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?)),
                ).optional().map_err(sql_error)?
                    .ok_or_else(||err(ErrorCode::NotFound,"evaluation run does not exist"))?;
                match row.0.as_str(){
                    "CANCELLED"=>return Ok(json!({"id":id,"status":"CANCELLED"})),
                    "QUEUED"|"RUNNING"=>{},
                    _=>return Err(err(ErrorCode::Conflict,"evaluation run has already finished")),
                }
                if let Some(assignment)=row.1
                    && let Some(mut control)=Control::read(db,&assignment,now)?
                    && !control.state.terminal() {
                    control.command(db,"cancel",now)?;
                }
                db.execute("UPDATE fusion_evaluation_leases_v1 SET status='CANCELLED' WHERE run=? AND status='LEASED'",[&id])
                    .map_err(sql_error)?;
                db.execute("UPDATE fusion_evaluation_runs_v1 SET status='CANCELLED',reason='ADMIN_CANCELLED',updated=? WHERE id=?",
                    params![now,id]).map_err(sql_error)?;
                Ok(json!({"id":id,"status":"CANCELLED","reason":"ADMIN_CANCELLED"}))
            })?
            .resolve()
            .await
    }
}

fn put_variant(
    db: &Connection,
    now: u64,
    profile: &str,
    variant: &str,
    hash: Sha256Digest,
    provenance: &str,
    manifest: Value,
) -> Result<Value> {
    let scope_ok = match (profile, variant, provenance) {
        ("ministral3b-ffa-r8-v1", "cuda-nf4", "unverified" | "verified") => true,
        ("ministral3b-ffa-r8-v1", "mlx-4bit", "unverified" | "locally_attested") => true,
        ("tiny-test-ffa-r4", "mock" | "mlx-test", "unverified") => true,
        ("tiny-test-ffa-r4", "cpu-test", "unverified") => true,
        ("tiny-test-ffa-r4", "cpu-test", "verified") => manifest["fixture"] == true,
        _ => false,
    };
    if !scope_ok {
        return Err(err(
            ErrorCode::InvalidSchema,
            "invalid profile, variant or provenance",
        ));
    }
    if provenance == "unverified" {
        let existing=db.query_row("SELECT files_digest,provenance FROM model_variants WHERE profile_id=? AND variant_id=?",params![profile,variant],
            |row|Ok((row.get::<_,Option<String>>(0)?,row.get::<_,String>(1)?))).optional().map_err(sql_error)?;
        if let Some((prior, status)) = existing
            && status != "unverified"
        {
            if prior.as_deref() != Some(hash.to_string().as_str()) {
                return Err(err(
                    ErrorCode::Immutable,
                    "unverified data cannot replace a verified model",
                ));
            }
            return Ok(
                json!({"profile_id":profile,"variant_id":variant,"files_digest":hash,"provenance":status}),
            );
        }
    }
    db.execute("INSERT INTO model_variants(profile_id,variant_id,files_digest,provenance,manifest,updated_at) VALUES(?,?,?,?,?,?)
        ON CONFLICT(profile_id,variant_id) DO UPDATE SET files_digest=excluded.files_digest,provenance=excluded.provenance,
        manifest=excluded.manifest,updated_at=excluded.updated_at",params![profile,variant,hash.to_string(),provenance,crate::record(&manifest)?,now]).map_err(sql_error)?;
    let view = json!({"profile_id":profile,"variant_id":variant,"files_digest":hash,"provenance":provenance});
    crate::audit(db, now, "model.register", &view)?;
    Ok(view)
}
