use super::*;
use kvalah_core::{ExperimentId, Sha256Digest};
use kvalah_fusion::dataset::{self, MAX_PAYLOAD, Selection};
use kvalah_fusion::evaluation::Split;
use kvalah_storage::Artifact;
use serde_json::json;
use std::{
    collections::BTreeMap,
    io::{Cursor, Read},
};

fn dataset_id(manifest: &Value) -> Result<String> {
    let edition = manifest["dataset_id"]
        .as_str()
        .filter(|s| {
            (1..=64).contains(&s.len())
                && s.as_bytes()[0].is_ascii_alphanumeric()
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        })
        .ok_or_else(|| err(ErrorCode::DatasetInvalid, "invalid dataset id"))?;
    let revision = manifest["revision"]
        .as_str()
        .filter(|s| {
            (1..=40).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
        .ok_or_else(|| err(ErrorCode::DatasetInvalid, "invalid dataset revision"))?;
    Ok(format!("{edition}@{revision}"))
}

fn data_record(db: &Connection, id: &str) -> Result<(Value, Sha256Digest)> {
    let (manifest, hash) = db
        .query_row(
            "SELECT manifest,manifest_hash FROM datasets WHERE id=?",
            [id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or_else(|| err(ErrorCode::DatasetRequired, "registered dataset not found"))?;
    Ok((decode(&manifest)?, hash.parse()?))
}

impl Coordinator {
    pub async fn desktop_register_dataset(
        &self,
        manifest: Value,
        shards: BTreeMap<[u8; 32], Vec<u8>>,
    ) -> Result<Value> {
        let id = dataset_id(&manifest)?;
        let raw = canonical(&manifest)?;
        let hash = sha256(&raw);
        let now = self.now();
        let existing = self
            .read({
                let id = id.clone();
                move |db| {
                    db.query_row(
                        "SELECT manifest_hash FROM datasets WHERE id=?",
                        [id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(sql_error)
                }
            })
            .await?;
        if existing
            .as_ref()
            .is_some_and(|actual| actual != &hash.to_string())
        {
            return Err(err(
                ErrorCode::Immutable,
                "dataset revision is already registered",
            ));
        }
        let mut referenced = std::collections::BTreeSet::new();
        dataset::validate_import(&manifest, hash, |digest| {
            referenced.insert(*digest.as_bytes());
            shards
                .get(digest.as_bytes())
                .cloned()
                .ok_or_else(|| err(ErrorCode::DatasetInvalid, "dataset shard missing"))
        })?;
        if referenced.len() != shards.len()
            || manifest["split_counts"]["train"].as_u64().unwrap_or(0) == 0
        {
            return Err(err(
                ErrorCode::DatasetInvalid,
                "empty Train or unreferenced dataset shards",
            ));
        }
        for (sha256, bytes) in shards {
            self.store
                .publish_coordinator(
                    Artifact {
                        sha256: Sha256Digest::from_bytes(sha256),
                        bytes: bytes.len() as u64,
                    },
                    "dataset-shard".into(),
                    now,
                    Cursor::new(bytes),
                )?
                .resolve()
                .await?;
        }
        self.store
            .publish_coordinator(
                Artifact {
                    sha256: hash,
                    bytes: raw.len() as u64,
                },
                "dataset".into(),
                now,
                Cursor::new(raw),
            )?
            .resolve()
            .await?;
        self.write(move |db| {
            let stored = record(&manifest)?;
            db.execute(
                "INSERT OR IGNORE INTO datasets VALUES(?,?,?,?)",
                params![id, stored, hash.to_string(), now],
            )
            .map_err(sql_error)?;
            let (_, actual) = data_record(db, &id)?;
            if actual != hash {
                return Err(err(
                    ErrorCode::Immutable,
                    "dataset revision changed before commit",
                ));
            }
            audit(
                db,
                now,
                "dataset.register",
                &json!({"id":id,"manifest_sha256":hash}),
            )?;
            Ok(json!({"id":id,"manifest_hash":hash,"manifest":manifest}))
        })
        .await
    }

    pub async fn desktop_dataset(&self, id: String) -> Result<(Value, Sha256Digest)> {
        self.read(move |db| data_record(db, &id)).await
    }

    pub async fn desktop_dataset_window(
        &self,
        id: String,
        start: usize,
        count: usize,
    ) -> Result<Vec<(String, kvalah_fusion::round::TrainRow)>> {
        let cas = self.cas.clone();
        self.read(move |db| {
            let (manifest, _) = data_record(db, &id)?;
            dataset::train_labeled_window(&manifest, start, count, |sha| {
                read_artifact(db, &cas, sha, MAX_PAYLOAD)
            })
        })
        .await
    }

    pub async fn desktop_dataset_split(&self, id: String, split: Split) -> Result<Selection> {
        let cas = self.cas.clone();
        self.read(move |db| {
            let (manifest, hash) = data_record(db, &id)?;
            dataset::select_for_evaluation(&manifest, hash, split, |sha| {
                read_artifact(db, &cas, sha, MAX_PAYLOAD)
            })
        })
        .await
    }

    pub async fn desktop_experiment_checkpoint(
        &self,
        id: ExperimentId,
        initial: bool,
    ) -> Result<(Value, Vec<u8>)> {
        let cas = self.cas.clone();
        self.read(move|db|{
            let (run, config, state, frozen, eval, models):(String,String,String,String,Option<String>,String)=db.query_row(
                "SELECT run_id,config,state,frozen_a_hash,eval,model_snapshot FROM experiments WHERE id=?",[id.as_str()],
                |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).map_err(sql_error)?;
            let (checkpoint,round):(String,u64)=if initial {
                db.query_row("SELECT initial_hash,0 FROM experiments WHERE id=?",[id.as_str()],|r|Ok((r.get(0)?,r.get(1)?)))
            } else {
                db.query_row("SELECT hash,round_idx FROM checkpoints WHERE experiment_id=? AND round_idx>0 ORDER BY round_idx DESC LIMIT 1",
                    [id.as_str()],|r|Ok((r.get(0)?,r.get(1)?)))
            }.optional().map_err(sql_error)?.ok_or_else(||err(ErrorCode::NotFound,"checkpoint is missing"))?;
            let hash=checkpoint.parse()?;
            let object:Value=decode(&config)?;
            let bytes=read_artifact(db,&cas,hash,64<<20)?;
            Ok((json!({"hash":hash,"round":round,"config":object,"run_id":run,"experiment_id":id,"state":state,
                "frozen_a_hash":frozen,"models":decode::<Value>(&models)?,"eval":eval.map(|s|decode::<Value>(&s)).transpose()?}),bytes))
        }).await
    }

    pub async fn desktop_smoke_status(
        &self,
        id: ExperimentId,
        request: String,
        workers: Value,
    ) -> Result<Option<Value>> {
        self.read(move |db| {
            let saved = db
                .query_row(
                    "SELECT config,eval FROM experiments WHERE id=?",
                    [id.as_str()],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .optional()
                .map_err(sql_error)?;
            let Some((config, eval)) = saved else {
                return Ok(None);
            };
            let config: Value = decode(&config)?;
            if config["desktop_smoke_request"] != request || config["target_device_ids"] != workers
            {
                return Err(err(
                    ErrorCode::DuplicateDifferent,
                    "Smoke request already has a different Worker binding",
                ));
            }
            let mut result = crate::plan::experiment_status(db, id.as_str())?;
            result["eval"] = eval
                .as_deref()
                .map(decode::<Value>)
                .transpose()?
                .unwrap_or_default();
            Ok(Some(result))
        })
        .await
    }

    pub async fn desktop_pending_smoke_validation(&self) -> Result<Option<ExperimentId>> {
        self.read(|db|db.query_row("SELECT id FROM experiments WHERE state='EVALUATING'
            AND json_extract(config,'$.desktop_smoke_request') IS NOT NULL ORDER BY created_at,id LIMIT 1",[],
            |r|r.get::<_,String>(0)).optional().map_err(sql_error)?.map(|id|id.parse()).transpose()).await
    }

    pub async fn desktop_record_smoke_validation(
        &self,
        id: ExperimentId,
        initial: bool,
        hash: Sha256Digest,
        dataset: Sha256Digest,
        evidence: Value,
    ) -> Result<Value> {
        let now = self.now();
        let signer = self.identity.clone();
        self.write(move|db|{
            let stage=if initial{"initial"}else{"final"};
            let state=if initial{"CREATED"}else{"EVALUATING"};
            let (cfg,saved,first):(String,Option<String>,String)=db.query_row("SELECT config,eval,initial_hash FROM experiments WHERE id=? AND state=?",
                params![id.as_str(),state],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(sql_error)?
                .ok_or_else(||err(ErrorCode::Stale,"Smoke Validation no longer matches an active stage"))?;
            let config:Value=decode(&cfg)?;
            let dataset_id=config["dataset_id"].as_str().ok_or_else(||err(ErrorCode::DatasetRequired,"missing Smoke dataset binding"))?;
            let (manifest,digest)=data_record(db,dataset_id)?;
            let expected=if initial{first}else{db.query_row("SELECT hash FROM checkpoints WHERE experiment_id=? AND round_idx>0 ORDER BY round_idx DESC LIMIT 1",
                [id.as_str()],|r|r.get::<_,String>(0)).map_err(sql_error)?};
            if !config["desktop_smoke_request"].is_string() || config["eval"][stage]!=true || digest!=dataset
                || hash.to_string()!=expected || evidence["rows"]!=manifest["split_counts"]["validation"]
                || evidence["tokens"]!=manifest["tokens_by_split"]["validation"]["supervised"] || evidence["optimizer_steps"]!=0 {
                return Err(err(ErrorCode::Stale,"Smoke Validation differs from the pinned evaluation contract"));
            }
            let mut eval=saved.as_deref().map(decode::<Value>).transpose()?.filter(Value::is_object).unwrap_or_else(||json!({}));
            if eval[stage]["status"]=="DONE" {return Ok(eval[stage].clone());}
            let mut result=evidence;
            result["format"]=json!("kvalah-compute-smoke-validation/1");result["status"]=json!("DONE");result["split"]=json!("validation");
            result["stage"]=json!(stage);result["checkpoint"]=json!(hash);result["dataset_sha256"]=json!(dataset);result["at"]=json!(now);
            result["coordinator_signature"]=json!(signer.sign(&result)?);
            eval[stage]=result.clone();
            db.execute("UPDATE experiments SET eval=?,state=?,finished_at=? WHERE id=?",params![record(&eval)?,
                if initial{state}else{"COMPLETED"},(!initial).then_some(now),id.as_str()]).map_err(sql_error)?;
            audit(db,now,"eval.smoke",&json!({"id":id,"stage":stage,"checkpoint":hash,"dataset":dataset}))?;
            Ok(result)
        }).await
    }

    pub async fn desktop_record_test(
        &self,
        id: ExperimentId,
        hash: Sha256Digest,
        dataset: Sha256Digest,
        evidence: Value,
    ) -> Result<Value> {
        let now = self.now();
        let signer = self.identity.clone();
        self.write(move|db|{
            let (config,prior):(String,Option<String>)=db.query_row("SELECT config,eval FROM experiments WHERE id=? AND state='COMPLETED'",
                [id.as_str()],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(sql_error)?
                .ok_or_else(||err(ErrorCode::InvalidTransition,"finish the experiment before Test evaluation"))?;
            let config:Value=decode(&config)?;
            let dataset_id=config["dataset_id"].as_str().ok_or_else(||err(ErrorCode::DatasetRequired,"missing dataset binding"))?;
            let (manifest,digest)=data_record(db,dataset_id)?;
            let expected=db.query_row("SELECT hash FROM checkpoints WHERE experiment_id=? AND round_idx>0 ORDER BY round_idx DESC LIMIT 1",
                [id.as_str()],|r|r.get::<_,String>(0)).map_err(sql_error)?;
            if digest!=dataset || expected!=hash.to_string() || evidence["rows"]!=manifest["split_counts"]["test"]
                || evidence["tokens"]!=manifest["tokens_by_split"]["test"]["supervised"] {
                return Err(err(ErrorCode::Stale,"Test evaluation no longer matches its pinned checkpoint and dataset"));
            }
            let mut eval=prior.as_deref().map(decode::<Value>).transpose()?.filter(Value::is_object).unwrap_or_else(||json!({}));
            if eval["test"]["status"]=="DONE" && eval["test"]["checkpoint"]==json!(hash) {return Ok(eval["test"].clone());}
            let mut result=evidence;
            result["format"]=json!("kvalah-compute-test/1");result["status"]=json!("DONE");result["split"]=json!("test");
            result["checkpoint"]=json!(hash);result["dataset_id"]=json!(dataset_id);result["dataset_sha256"]=json!(dataset);
            result["group_audit_sha256"]=json!(sha256(&canonical(&manifest["group_audit"])?));
            result["test_groups_sha256"]=manifest["group_audit"]["fingerprints"]["test"].clone();
            result["at"]=json!(now);
            let signature=signer.sign(&result)?;
            result["coordinator_signature"]=json!(signature);
            eval["test"]=result.clone();
            db.execute("UPDATE experiments SET eval=? WHERE id=?",params![record(&eval)?,id.as_str()]).map_err(sql_error)?;
            audit(db,now,"eval.test",&json!({"id":id,"checkpoint":hash,"dataset":dataset}))?;
            Ok(result)
        }).await
    }

    pub async fn desktop_report(
        &self,
        id: ExperimentId,
        include_weights: bool,
        aliases: bool,
    ) -> Result<BTreeMap<String, Vec<u8>>> {
        let cas = self.cas.clone();
        let project = self.identity.project.clone();
        self.read(move|db|{
            let exp=db.query_row("SELECT run_id,name,state,config,config_hash,initial_hash,frozen_a_hash,created_at,started_at,finished_at,blocker,eval
                FROM experiments WHERE id=?",[id.as_str()],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,
                r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,String>(5)?,r.get::<_,String>(6)?,r.get::<_,u64>(7)?,
                r.get::<_,Option<u64>>(8)?,r.get::<_,Option<u64>>(9)?,r.get::<_,Option<String>>(10)?,r.get::<_,Option<String>>(11)?))).map_err(sql_error)?;
            let config:Value=decode(&exp.3)?;
            let dataset=config["dataset_id"].as_str().ok_or_else(||err(ErrorCode::DatasetRequired,"report dataset is missing"))?;
            let (manifest,_)=data_record(db,dataset)?;
            let mut stmt=db.prepare("SELECT idx,attempt,state,parent_hash,checkpoint_hash,accepted,excluded,aggregation_ms,eval FROM rounds
                WHERE experiment_id=? ORDER BY idx,attempt LIMIT 400").map_err(sql_error)?;
            let values=stmt.query_map([id.as_str()],|r|Ok((r.get::<_,u64>(0)?,r.get::<_,u64>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,
                r.get::<_,Option<String>>(4)?,r.get::<_,Option<String>>(5)?,r.get::<_,Option<String>>(6)?,r.get::<_,Option<u64>>(7)?,r.get::<_,Option<String>>(8)?)))
                .map_err(sql_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(sql_error)?;
            if values.len()>=400{return Err(err(ErrorCode::TooLarge,"too many rounds for a bounded report"));}
            let mut models=Vec::new();
            let mut labels=BTreeMap::new();
            let mut rounds=Vec::new(); let mut weights=std::collections::BTreeSet::new();
            weights.insert(exp.5.clone());
            for (idx,attempt,state,parent,checkpoint,accepted,excluded,aggregation,eval) in values {
                let mut accepted:Value=accepted.as_deref().map(decode).transpose()?.unwrap_or_else(||json!([]));
                if let Some(updates)=accepted.as_array_mut(){for update in updates {
                    if let Some(key)=update["payload_sha"].as_str(){weights.insert(key.to_owned());}
                    if let Some(device)=update["device_id"].as_str() {
                        let count=labels.len()+1;
                        let label=labels.entry(device.to_owned()).or_insert_with(|| {
                            if aliases {db.query_row("SELECT alias FROM devices WHERE id=?",[device],|r|r.get::<_,String>(0)).ok()}
                                else{None}.unwrap_or_else(||format!("device-{count}"))
                        });
                        if let Some(fields)=update.as_object_mut(){fields.remove("device_id");fields.insert("device".into(),json!(label));}
                    }
                }}
                weights.insert(parent.clone());
                weights.extend(checkpoint.iter().cloned());
                rounds.push(json!({"idx":idx,"attempt":attempt,"state":state,"parent_hash":parent,"checkpoint_hash":checkpoint,
                    "accepted":accepted,"excluded":excluded.as_deref().map(decode::<Value>).transpose()?,"aggregation_ms":aggregation,
                    "eval":eval.as_deref().map(decode::<Value>).transpose()?}));
                if idx==0 && attempt==1 && let Ok(plan)=crate::plan::get_plan(db,id.as_str(),idx,attempt) {
                    models.push(json!({"profile_id":plan.variant.profile(),"variant_id":plan.variant.variant(),"files_digest":plan.model_digest}));
                }
            }
            let ev=exp.11.as_deref().map(decode::<Value>).transpose()?.unwrap_or_else(||json!({"status":"NOT RUN"}));
            let mut output=BTreeMap::new();
            let completed=rounds.iter().filter(|r|r["state"]=="COMMITTED").count();
            let notes=json!({"format":"kvalah-compute-report/1","includes_weights":include_weights,"aliases":if aliases{"included"}else{"replaced by device-N labels"},
                "note":"Engineering report from an isolated Compute experiment"});
            let experiment=json!({"id":id,"run_id":exp.0,"name":exp.1,"state":exp.2,"config":config,"config_hash":exp.4,
                "initial_hash":exp.5,"frozen_a_hash":exp.6,"created_at":exp.7,"started_at":exp.8,"finished_at":exp.9,
                "blocker":exp.10.as_deref().map(decode::<Value>).transpose()?,"project_id":project,"committed_rounds":completed,
                "target_rounds":config["rounds"]});
            let devices=labels.into_values().map(|label|json!({"label":label})).collect::<Vec<_>>();
            let mut accepted_events=db.prepare("SELECT seq,ts,severity,code FROM events WHERE experiment_id=? ORDER BY seq LIMIT 10000").map_err(sql_error)?;
            let events=accepted_events.query_map([id.as_str()],|r|Ok(json!({"seq":r.get::<_,u64>(0)?,"ts":r.get::<_,u64>(1)?,
                "severity":r.get::<_,String>(2)?,"code":r.get::<_,String>(3)?}))).map_err(sql_error)?
                .collect::<rusqlite::Result<Vec<_>>>().map_err(sql_error)?;
            for (name, mut datum) in [("experiment.json",experiment),("rounds.json",json!(rounds)),("dataset-manifest.json",manifest),
                ("model-variants.json",json!(models)),("devices.json",json!(devices)),("evaluation.json",ev),("events.json",json!(events)),("README.json",notes)] {
                redact(&mut datum);
                output.insert(name.to_owned(),serde_json::to_vec_pretty(&datum).map_err(|_|err(ErrorCode::Internal,"cannot encode report"))?);
            }
            if include_weights {
                let mut limit=256<<20;
                for hash in weights {
                    let artifact=read_artifact(db,&cas,hash.parse()?,limit)?;
                    limit-=artifact.len();
                    output.insert(format!("weights/{hash}.safetensors"),artifact);
                }
            }
            Ok(output)
        }).await
    }
}

fn redact(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                let key = key.to_ascii_lowercase();
                if value.is_string()
                    && key != "tokenizer_hash"
                    && [
                        "secret",
                        "token",
                        "password",
                        "private",
                        "key_material",
                        "endpoint",
                    ]
                    .iter()
                    .any(|pattern| key.contains(pattern))
                {
                    *value = json!("[redacted]");
                } else {
                    redact(value);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact(item);
            }
        }
        _ => {}
    }
}

pub(crate) fn read_artifact(
    db: &Connection,
    cas: &ReadCas,
    hash: Sha256Digest,
    limit: usize,
) -> Result<Vec<u8>> {
    let bytes = db
        .query_row(
            "SELECT bytes FROM artifacts WHERE sha256=?",
            [hash.to_string()],
            |r| r.get::<_, u64>(0),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or_else(|| err(ErrorCode::NotFound, "artifact is not registered"))?;
    if bytes > limit as u64 {
        return Err(err(ErrorCode::TooLarge, "artifact exceeds Desktop limit"));
    }
    let mut reader = cas.open_verified(Artifact {
        sha256: hash,
        bytes,
    })?;
    let mut out = Vec::with_capacity(bytes as usize);
    reader
        .read_to_end(&mut out)
        .map_err(|_| err(ErrorCode::Unavailable, "cannot read verified artifact"))?;
    if out.len() as u64 != bytes {
        return Err(err(ErrorCode::HashMismatch, "artifact length changed"));
    }
    Ok(out)
}
