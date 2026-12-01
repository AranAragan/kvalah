use super::*;
use kvalah_core::{ExperimentId, Sha256Digest, TrainCursor};
use kvalah_protocol::{
    dto::Backend,
    tensors::{Layout, TensorSpec, verify_file},
};
use kvalah_scheduler::{ConfirmedRound, RoundContract};
use kvalah_storage::Artifact;
use serde::Deserialize;
use serde_json::json;
use std::io::Cursor;

const PROFILE: &str = "tiny-test-ffa-r4";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LabVariant {
    Mock,
    CpuTest,
}

impl LabVariant {
    pub(crate) fn profile(self) -> &'static str {
        PROFILE
    }
    pub(crate) fn variant(self) -> &'static str {
        match self {
            Self::Mock => "mock",
            Self::CpuTest => "cpu-test",
        }
    }
    pub(crate) fn backend(self) -> Backend {
        match self {
            Self::Mock => Backend::Mock,
            Self::CpuTest => Backend::TorchCpuTest,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentPlan {
    pub id: ExperimentId,
    pub run_id: String,
    pub config: Value,
    pub variant: LabVariant,
    pub model_digest: Option<Sha256Digest>,
    pub contract: RoundContract,
    pub confirmed_digest: Sha256Digest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RoundStage {
    Open,
    Collecting,
    Sealed,
    Aggregating,
    Evaluating,
    Committed,
    Rejected,
    Blocked,
    Cancelled,
}

impl RoundStage {
    fn db(self) -> &'static str {
        match self {
            Self::Open => "OPEN",
            Self::Collecting => "COLLECTING",
            Self::Sealed => "SEALING",
            Self::Aggregating => "AGGREGATING",
            Self::Evaluating => "EVALUATING",
            Self::Committed => "COMMITTED",
            Self::Rejected => "FAILED",
            Self::Blocked => "BLOCKED",
            Self::Cancelled => "CANCELLED",
        }
    }
}

pub(crate) fn tensor_specs(include_a: bool) -> Vec<TensorSpec> {
    let mut out = Vec::new();
    for layer in 0..2 {
        for (target, width) in [("q_proj", 64), ("v_proj", 32)] {
            let prefix = format!("layers.{layer}.self_attn.{target}");
            if include_a {
                out.push(TensorSpec {
                    name: format!("{prefix}.A"),
                    shape: vec![4, 64],
                    dtype: "F32".into(),
                    trainable: false,
                });
            }
            out.push(TensorSpec {
                name: format!("{prefix}.B"),
                shape: vec![width, 4],
                dtype: "F32".into(),
                trainable: true,
            });
        }
    }
    out
}

pub(crate) fn schema_digest() -> Result<Sha256Digest> {
    let schema = tensor_specs(true)
        .into_iter()
        .map(|s| (s.name, json!(s.shape)))
        .collect::<serde_json::Map<_, _>>();
    Ok(sha256(&canonical(
        &json!({"profile":PROFILE,"rank":4,"alpha":8,"schema":schema,
        "layout":"torch:A[r,in],B[out,r];le-f32"}),
    )?))
}

pub(crate) fn artifact(conn: &Connection, digest: Sha256Digest) -> Result<Artifact> {
    let bytes = conn
        .query_row(
            "SELECT bytes FROM artifacts WHERE sha256=?",
            [digest.to_string()],
            |r| r.get(0),
        )
        .map_err(sql_error)?;
    Ok(Artifact {
        sha256: digest,
        bytes,
    })
}

pub(crate) fn get_plan(
    conn: &Connection,
    id: &str,
    idx: u64,
    attempt: u64,
) -> Result<ExperimentPlan> {
    let text: String = conn
        .query_row(
            "SELECT plan FROM kvalah_coordinator_plan_v1 WHERE (experiment_id,idx,attempt)=(?,?,?)",
            params![id, idx, attempt],
            |r| r.get(0),
        )
        .map_err(sql_error)?;
    decode(&text)
}

fn bounds(cfg: &Value, key: &str, min: u64, max: u64) -> Result<u64> {
    cfg[key]
        .as_u64()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| {
            err(
                ErrorCode::InvalidSchema,
                "experiment configuration is out of bounds",
            )
        })
}

fn check_optimizer(config: &Value) -> Result<()> {
    let optimizer = &config["optimizer"];
    let clamp = |key: &str, min: f64, max: f64| {
        optimizer[key]
            .as_f64()
            .is_some_and(|n| (min..=max).contains(&n))
    };
    if !clamp("lr", 1e-7, 1e-1)
        || !clamp("clip_norm", 0.01, 100.0)
        || optimizer["reset"] != "per_round"
    {
        return Err(err(ErrorCode::InvalidSchema, "invalid optimizer settings"));
    }
    match optimizer["name"].as_str() {
        Some("sgd") => Ok(()),
        Some("adamw")
            if clamp("beta1", 0.0, 0.9999)
                && clamp("beta2", 0.0, 0.99999)
                && clamp("eps", 1e-12, 1e-3)
                && clamp("weight_decay", 0.0, 1.0) =>
        {
            Ok(())
        }
        _ => Err(err(ErrorCode::InvalidSchema, "invalid optimizer settings")),
    }
}

fn verify_plan(plan: &ExperimentPlan) -> Result<ConfirmedRound> {
    let cfg = &plan.config;
    let contract = plan.contract.clone().confirm(plan.confirmed_digest)?;
    let steps = bounds(cfg, "local_steps", 1, 200)?;
    let ttl = bounds(cfg, "lease_ttl_s", 30, 900)?;
    let deadline = bounds(cfg, "round_deadline_s", 60, 86_400)?;
    let name = cfg["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 320);
    if !plan
        .id
        .as_str()
        .strip_prefix("exp-")
        .is_some_and(|s| hex_width(s, 12))
        || !plan
            .run_id
            .strip_prefix("smoke-")
            .is_some_and(|s| hex_width(s, 6))
        || name.is_none()
        || cfg["preset"] != "smoke"
        || cfg["profile_id"] != PROFILE
        || cfg["task_type"] != "ffa_lora_sft"
        || cfg["update_kind"] != "absolute_b"
        || cfg["protocol_version"] != "2.0"
        || cfg["variants"] != json!([plan.variant.variant()])
        || cfg["dataset_id"] != plan.contract.dataset_id
        || ttl >= deadline
        || plan.variant == LabVariant::CpuTest && plan.model_digest.is_none()
        || cfg["batch_size"] != 1
        || cfg["max_length"] != plan.contract.context
        || ![256, 512].contains(&plan.contract.context)
        || cfg["quorum"]["target"] != plan.contract.quorum.target
        || cfg["quorum"]["min"] != plan.contract.quorum.min
        || cfg["quorum"]["mode"] != json!(plan.contract.quorum.mode)
        || cfg["quorum"]["min_tokens"].as_u64().unwrap_or(0)
            != plan.contract.quorum.min_tokens.get()
    {
        return Err(err(
            ErrorCode::ForbiddenScope,
            "use a verified synthetic Smoke plan",
        ));
    }
    let accumulation = bounds(cfg, "grad_accum", 1, 16)?;
    bounds(cfg, "rounds", 1, 3)?;
    bounds(cfg, "seed", 0, (1 << 31) - 1)?;
    for slot in &plan.contract.slots {
        let expected = cfg["slot_steps"]
            .get(usize::from(slot.slot))
            .and_then(Value::as_u64)
            .unwrap_or(steps);
        if expected != u64::from(slot.steps) || slot.row_ids.len() as u64 != expected * accumulation
        {
            return Err(err(
                ErrorCode::InvalidSchema,
                "shard must cover exactly the approved optimizer steps",
            ));
        }
    }
    check_optimizer(cfg)?;
    Ok(contract)
}

fn check_rows(plan: &ExperimentPlan, slot: &kvalah_scheduler::Slot, raw: &[u8]) -> Result<()> {
    let body: Value = serde_json::from_slice(raw)
        .map_err(|_| err(ErrorCode::DatasetInvalid, "cannot read shard"))?;
    let rows = body["rows"]
        .as_array()
        .filter(|r| r.len() == slot.row_ids.len())
        .ok_or_else(|| {
            err(
                ErrorCode::DatasetInvalid,
                "shard rows differ from the round contract",
            )
        })?;
    if body["dataset_id"] != plan.contract.dataset_id
        || body["slot"] != slot.slot
        || body["assignment_kind"] != "sft_rows"
    {
        return Err(err(ErrorCode::DatasetInvalid, "invalid shard binding"));
    }
    let mut masks = Vec::with_capacity(rows.len());
    let mut tokens = 0_u64;
    for (row, id) in rows.iter().zip(&slot.row_ids) {
        let ids = row["input_ids"]
            .as_array()
            .filter(|v| v.len() <= plan.contract.context as usize && v.len() > 1)
            .ok_or_else(|| err(ErrorCode::DatasetInvalid, "invalid tokenized input"))?;
        let target = row["target_mask"]
            .as_array()
            .filter(|m| m.len() == ids.len() && m.first() == Some(&json!(0)))
            .ok_or_else(|| err(ErrorCode::DatasetInvalid, "invalid target mask"))?;
        if row["id"] != *id
            || ids.iter().any(|v| v.as_u64().is_none())
            || target.iter().any(|v| v != 0 && v != 1)
        {
            return Err(err(
                ErrorCode::DatasetInvalid,
                "invalid immutable shard row",
            ));
        }
        tokens += target.iter().filter(|v| *v == 1).count() as u64;
        masks.push(&row["target_mask"]);
    }
    if tokens != slot.tokens.get() {
        return Err(err(
            ErrorCode::TokenMismatch,
            "target mask token count differs",
        ));
    }
    if sha256(&canonical(&masks)?) != slot.mask_checksum {
        return Err(err(ErrorCode::HashMismatch, "target mask checksum differs"));
    }
    Ok(())
}

impl Coordinator {
    pub async fn import_artifact(&self, bytes: Vec<u8>, kind: &str) -> Result<Artifact> {
        if bytes.is_empty()
            || bytes.len() > MAX_UPDATE
            || !matches!(kind, "checkpoint" | "assignment" | "dataset")
        {
            return Err(err(ErrorCode::InvalidSchema, "invalid laboratory artifact"));
        }
        let artifact = Artifact {
            sha256: sha256(&bytes),
            bytes: bytes.len() as u64,
        };
        let manifest = if kind == "dataset" {
            let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
                err(
                    ErrorCode::DatasetInvalid,
                    "invalid synthetic dataset manifest",
                )
            })?;
            let dataset = value["dataset_id"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 128);
            let revision = value["revision"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 16);
            if value["synthetic"] != true
                || value["status"] != "SMOKE_ONLY"
                || value["split_counts"]["train"].as_u64().unwrap_or(0) == 0
                || sha256(&canonical(&value)?) != artifact.sha256
            {
                return Err(err(
                    ErrorCode::DatasetInvalid,
                    "expected canonical synthetic Smoke manifest",
                ));
            }
            let (name, version) = dataset
                .zip(revision)
                .ok_or_else(|| err(ErrorCode::DatasetInvalid, "dataset identity is missing"))?;
            Some((format!("{name}@{version}"), value))
        } else {
            None
        };
        let at = self.now();
        self.store
            .publish_coordinator(artifact, kind.into(), at, Cursor::new(bytes))?
            .resolve()
            .await?;
        if let Some((id, manifest)) = manifest {
            let hash = artifact.sha256.to_string();
            self.write(move |db| {
                db.execute(
                    "INSERT OR IGNORE INTO datasets VALUES(?,?,?,?)",
                    params![id, record(&manifest)?, hash, at],
                )
                .map_err(sql_error)?;
                let actual: String = db
                    .query_row("SELECT manifest_hash FROM datasets WHERE id=?", [id], |r| {
                        r.get(0)
                    })
                    .map_err(sql_error)?;
                if actual != hash {
                    return Err(err(
                        ErrorCode::Immutable,
                        "dataset revision already refers to another manifest",
                    ));
                }
                Ok(())
            })
            .await?;
        }
        Ok(artifact)
    }

    async fn verified_inputs(&self, plan: &ExperimentPlan) -> Result<Sha256Digest> {
        let p = plan.clone();
        let cas = self.cas.clone();
        self.read(move |db| {
            let registered: String = db
                .query_row(
                    "SELECT manifest_hash FROM datasets WHERE id=?",
                    [&p.contract.dataset_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql_error)?
                .ok_or_else(|| {
                    err(
                        ErrorCode::DatasetRequired,
                        "approved synthetic dataset is missing",
                    )
                })?;
            if registered != p.contract.dataset_sha256.to_string() {
                return Err(err(
                    ErrorCode::HashMismatch,
                    "dataset revision differs from the confirmed contract",
                ));
            }
            let adapter = artifact(db, p.contract.parent)?;
            if adapter.bytes > MAX_UPDATE as u64 {
                return Err(err(ErrorCode::TooLarge, "adapter exceeds laboratory limit"));
            }
            let mut file = cas.open_verified(adapter)?;
            let tensors = verify_file(
                &mut file,
                adapter.bytes,
                Layout::Legacy,
                Some(&tensor_specs(true)),
            )?;
            for slot in &p.contract.slots {
                let shard = artifact(db, slot.shard)?;
                if shard.bytes > MAX_UPDATE as u64 {
                    return Err(err(ErrorCode::TooLarge, "shard exceeds laboratory limit"));
                }
                let mut bytes = Vec::new();
                cas.download(shard, &mut bytes)?;
                check_rows(&p, slot, &bytes)?;
            }
            Ok(tensors.frozen)
        })
        .await
    }

    pub async fn create_experiment(&self, mut plan: ExperimentPlan) -> Result<Value> {
        let confirmed = verify_plan(&plan)?;
        plan.contract = confirmed.contract().clone();
        let frozen = self.verified_inputs(&plan).await?;
        let at = self.now();
        let hash = sha256(&canonical(&plan.config)?);
        self.write(move |tx| {
            let id=plan.id.as_str();
            let models=if let Some(digest)=plan.model_digest {json!([{"variant_id":plan.variant.variant(),
                "files_digest":digest,"provenance":"synthetic","manifest":{"test_only":true}}])} else {json!([])};
            tx.execute("INSERT INTO experiments(id,run_id,name,config,config_hash,state,created_at,initial_hash,frozen_a_hash,model_snapshot)
                VALUES(?,?,?,?,?,'CREATED',?,?,?,?)",params![id,plan.run_id,plan.config["name"].as_str(),
                    record(&plan.config)?,hash.to_string(),at,plan.contract.parent.to_string(),frozen.to_string(),record(&models)?]).map_err(sql_error)?;
            tx.execute("INSERT INTO kvalah_coordinator_cursor_v1(experiment_id,cursor_epoch,cursor_index) VALUES(?,?,?)",
                params![id,plan.contract.cursor.epoch.get(),plan.contract.cursor.index.get()]).map_err(sql_error)?;
            insert_plan(tx,&plan,0,1)?;
            audit(tx,at,"experiment.create",&json!({"id":id,"config_hash":hash,"contract":plan.confirmed_digest}))?;
            event(tx,at,("info","experiment.created"),(Some(id),None,None),&json!({"run_id":plan.run_id}))?;
            experiment_status(tx,id)
        }).await
    }

    pub async fn start_experiment(&self, id: ExperimentId) -> Result<Value> {
        let at = self.now();
        self.write(move |tx| {
            let id=id.as_str();
            let state:String=tx.query_row("SELECT state FROM experiments WHERE id=?",[id],|r|r.get(0)).map_err(sql_error)?;
            if state!="CREATED" { return Err(err(ErrorCode::InvalidTransition,"experiment already started")); }
            let plan=get_plan(tx,id,0,1)?;
            open_round(tx,&plan,0,1,at)?;
            tx.execute("UPDATE experiments SET started_at=? WHERE id=?",params![at,id]).map_err(sql_error)?;
            tx.execute("INSERT INTO checkpoints SELECT initial_hash,id,0,?,json_object('kind','laboratory_init','parent',NULL) FROM experiments WHERE id=?",
                params![at,id]).map_err(sql_error)?;
            audit(tx,at,"experiment.start",&json!({"id":id}))?;
            experiment_status(tx,id)
        }).await
    }

    pub async fn continue_round(&self, mut plan: ExperimentPlan) -> Result<Value> {
        let confirmed = verify_plan(&plan)?;
        plan.contract = confirmed.contract().clone();
        let frozen = self.verified_inputs(&plan).await?;
        let at = self.now();
        let hash = sha256(&canonical(&plan.config)?).to_string();
        self.write(move |tx| {
            let id=plan.id.as_str();
            let (cfg,round,run,expected_frozen,state):(String,u64,String,String,String)=tx.query_row(
                "SELECT config_hash,current_round,run_id,frozen_a_hash,state FROM experiments WHERE id=?",[id],
                |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).map_err(sql_error)?;
            let previous=get_plan(tx,id,round,attempt(tx,id,round)?)?;
            let parent:String=tx.query_row("SELECT hash FROM checkpoints WHERE experiment_id=? AND round_idx=?",
                params![id,round+1],|r|r.get(0)).map_err(sql_error)?;
            if state!="PAUSED"||hash!=cfg||run!=plan.run_id||previous.model_digest!=plan.model_digest
                || previous.variant!=plan.variant||frozen.to_string()!=expected_frozen
                || cursor(tx,id)?!=plan.contract.cursor||parent!=plan.contract.parent.to_string()
                || previous.contract.dataset_sha256!=plan.contract.dataset_sha256||round+1>=bounds(&plan.config,"rounds",1,3)?
            {
                return Err(err(ErrorCode::Stale,"round continuation does not match the committed lineage"));
            }
            insert_plan(tx,&plan,round+1,1)?;
            open_round(tx,&plan,round+1,1,at)?;
            experiment_status(tx,id)
        }).await
    }

    pub async fn experiment_status(&self, id: ExperimentId) -> Result<Value> {
        self.read(move |tx| experiment_status(tx, id.as_str()))
            .await
    }

    pub async fn pause_experiment(&self, id: ExperimentId, pause: bool) -> Result<Value> {
        let at = self.now();
        self.write(move |tx| {
            let id=id.as_str();
            let (before,after,code)=if pause {("RUNNING","PAUSED","experiment.paused")} else {("PAUSED","RUNNING","experiment.resumed")};
            let changed=tx.execute("UPDATE experiments SET state=? WHERE id=? AND state=? AND EXISTS
                (SELECT 1 FROM rounds WHERE experiment_id=experiments.id AND idx=experiments.current_round AND state IN ('OPEN','COLLECTING'))",
                params![after,id,before]).map_err(sql_error)?;
            if changed!=1 {return Err(err(ErrorCode::InvalidTransition,"experiment cannot change participation state"));}
            audit(tx,at,code,&json!({"id":id}))?;
            event(tx,at,("info",code),(Some(id),None,None),&Value::Null)?;
            experiment_status(tx,id)
        }).await
    }

    pub async fn cancel_experiment(&self, id: ExperimentId) -> Result<Value> {
        let at = self.now();
        self.write(move |tx| {
            let id=id.as_str();
            let changed=tx.execute("UPDATE experiments SET state='CANCELLED',finished_at=? WHERE id=? AND state IN ('CREATED','RUNNING','PAUSED','BLOCKED')
                AND EXISTS (SELECT 1 FROM kvalah_coordinator_cursor_v1 WHERE experiment_id=?)",params![at,id,id]).map_err(sql_error)?;
            if changed!=1 {return Err(err(ErrorCode::InvalidTransition,"experiment is already finished"));}
            tx.execute("UPDATE rounds SET state='CANCELLED' WHERE experiment_id=? AND state IN ('OPEN','COLLECTING','BLOCKED','SEALING','AGGREGATING','EVALUATING')",[id]).map_err(sql_error)?;
            close_leases(tx,id,"cancelled")?;
            audit(tx,at,"experiment.cancel",&json!({"id":id}))?;
            event(tx,at,("warn","experiment.cancelled"),(Some(id),None,None),&Value::Null)?;
            experiment_status(tx,id)
        }).await
    }

    pub async fn finish_after_round(&self, id: ExperimentId) -> Result<Value> {
        let at = self.now();
        self.write(move |tx| {
            let id=id.as_str();
            let changed=tx.execute("UPDATE kvalah_coordinator_cursor_v1 SET finish_after_round=1 WHERE experiment_id=? AND
                EXISTS(SELECT 1 FROM experiments WHERE id=? AND state='RUNNING')",params![id,id]).map_err(sql_error)?;
            if changed!=1 {return Err(err(ErrorCode::InvalidTransition,"experiment has no running round"));}
            audit(tx,at,"experiment.finish_after_round",&json!({"id":id}))?;
            experiment_status(tx,id)
        }).await
    }

    pub async fn retry_round(&self, id: ExperimentId) -> Result<Value> {
        let at = self.now();
        let cas = self.cas.clone();
        self.write(move |tx| {
            let id=id.as_str();
            let idx:u64=tx.query_row("SELECT current_round FROM experiments WHERE id=? AND state='BLOCKED'",[id],|r|r.get(0)).map_err(sql_error)?;
            let prev=attempt(tx,id,idx)?;
            let plan=get_plan(tx,id,idx,prev)?;
            tx.execute("UPDATE rounds SET state='FAILED' WHERE (experiment_id,idx,attempt)=(?,?,?) AND state='BLOCKED'",
                params![id,idx,prev]).map_err(sql_error)?;
            insert_plan(tx,&plan,idx,prev+1)?;
            open_round(tx,&plan,idx,prev+1,at)?;
            if plan.config["reuse_accepted_updates"]==true {
                let mut query=tx.prepare("SELECT n.id,u.update_id,u.payload_sha,u.bytes,d.id FROM assignments n JOIN assignments a
                      ON (a.experiment_id,a.round_idx,a.slot,a.rows_sha,a.mask_checksum)=(n.experiment_id,n.round_idx,n.slot,n.rows_sha,n.mask_checksum)
                    JOIN tasks t ON t.assignment_id=a.id JOIN updates u ON u.task_id=t.task_id
                    JOIN devices d ON d.id=t.device_id
                    WHERE (n.experiment_id,n.round_idx,n.round_attempt)=(?,?,?) AND a.round_attempt<=?
                    AND a.expected_tokens=n.expected_tokens AND u.state='accepted' AND d.state='active'
                    ORDER BY n.slot,a.round_attempt DESC,u.accepted_at DESC,u.update_id").map_err(sql_error)?;
                let candidates=query.query_map(params![id,idx,prev+1,prev],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,
                    r.get::<_,String>(2)?,r.get::<_,u64>(3)?,r.get::<_,String>(4)?)))
                    .map_err(sql_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(sql_error)?;
                let mut used_workers=std::collections::HashSet::new();
                let mut used_slots=std::collections::HashSet::new();
                for (slot,update,digest,bytes,device) in candidates {
                    if used_workers.contains(&device)||used_slots.contains(&slot) {continue;}
                    let artifact=Artifact{sha256:digest.parse()?,bytes};
                    if cas.open_verified(artifact).is_err() {continue;}
                    tx.execute("INSERT INTO round_reuse(assignment_id,update_id) VALUES(?,?)",
                        params![slot,update]).map_err(sql_error)?;
                    tx.execute("UPDATE assignments SET state='accepted' WHERE id=?",[&slot]).map_err(sql_error)?;
                    used_workers.insert(device);
                    used_slots.insert(slot);
                }
            }
            event(tx,at,("info","round.retry"),(Some(id),None,None),&json!({"attempt":prev+1}))?;
            experiment_status(tx,id)
        }).await
    }

    pub async fn tick(&self) -> Result<()> {
        let at = self.now();
        self.write(move |tx| {
            expire(tx,at)?;
            let mut stmt=tx.prepare("SELECT e.id,e.current_round,r.attempt,r.deadline_at FROM experiments e JOIN rounds r
                ON e.id=r.experiment_id AND e.current_round=r.idx JOIN kvalah_coordinator_plan_v1 p
                ON (p.experiment_id,p.idx,p.attempt)=(r.experiment_id,r.idx,r.attempt)
                WHERE e.state='RUNNING' AND r.state IN ('OPEN','COLLECTING')").map_err(sql_error)?;
            let open=stmt.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,u64>(1)?,r.get::<_,u64>(2)?,r.get::<_,u64>(3)?)))
                .map_err(sql_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(sql_error)?;
            for (id,idx,generation,deadline) in open {
                if !seal(tx,&id,idx,generation,at)?&&deadline<=at {
                    tx.execute("UPDATE rounds SET state='BLOCKED',blocker=json_object('reason','below_quorum_at_deadline') WHERE (experiment_id,idx,attempt)=(?,?,?)",
                        params![id,idx,generation]).map_err(sql_error)?;
                    tx.execute("UPDATE experiments SET state='BLOCKED',blocker=json_object('reason','below_quorum_at_deadline') WHERE id=?",[&id]).map_err(sql_error)?;
                    close_leases(tx,&id,"void")?;
                    event(tx,at,("error","round.blocked"),(Some(&id),None,None),&json!({"reason":"below_quorum_at_deadline"}))?;
                }
            }
            tx.execute("DELETE FROM upload_chunks WHERE update_id IN (SELECT update_id FROM upload_sessions WHERE expires_at<=?)",[at]).map_err(sql_error)?;
            tx.execute("DELETE FROM upload_sessions WHERE expires_at<=?",[at]).map_err(sql_error)?;
            Ok(())
        }).await
    }

    pub(crate) async fn recover(&self) -> Result<()> {
        let cas = self.cas.clone();
        self.read(move |db| {
            let mut stmt=db.prepare("SELECT c.hash FROM checkpoints c JOIN kvalah_coordinator_cursor_v1 a ON a.experiment_id=c.experiment_id").map_err(sql_error)?;
            for row in stmt.query_map([],|r|r.get::<_,String>(0)).map_err(sql_error)? {
                cas.open_verified(artifact(db,row.map_err(sql_error)?.parse()?)?)?;
            }
            Ok(())
        }).await?;
        self.tick().await
    }

    /// Control transitions for a labelled test executor. The executor supplies
    /// the synthetic checkpoint, and this method only validates durable effects.
    pub async fn advance_test_executor(
        &self,
        id: ExperimentId,
        into: RoundStage,
        checkpoint: Option<Sha256Digest>,
    ) -> Result<Value> {
        let at = self.now();
        let cas = self.cas.clone();
        self.write(move |tx| {
            let id=id.as_str();
            let (idx,state,expected_a):(u64,String,String)=tx.query_row("SELECT current_round,state,frozen_a_hash FROM experiments WHERE id=?",
                [id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(sql_error)?;
            let generation=attempt(tx,id,idx)?;
            let (current,original):(String,Option<String>)=tx.query_row("SELECT state,checkpoint_hash FROM rounds WHERE (experiment_id,idx,attempt)=(?,?,?)",
                params![id,idx,generation],|r|Ok((r.get(0)?,r.get(1)?))).map_err(sql_error)?;
            if current==into.db() {
                if into==RoundStage::Committed && original!=checkpoint.map(|digest|digest.to_string()) {
                    return Err(err(ErrorCode::DuplicateDifferent,"another checkpoint already committed"));
                }
                return experiment_status(tx,id);
            }
            if !matches!(state.as_str(),"RUNNING"|"PAUSED") {return Err(err(ErrorCode::InvalidTransition,"experiment has stopped"));}
            let plan=get_plan(tx,id,idx,generation)?;
            if !matches!((current.as_str(),into),("SEALING",RoundStage::Aggregating)|("AGGREGATING",RoundStage::Evaluating)|
                ("EVALUATING",RoundStage::Committed|RoundStage::Rejected)) {
                return Err(err(ErrorCode::InvalidTransition,"invalid executor transition"));
            }
            if into==RoundStage::Committed {
                let hash=checkpoint.ok_or_else(||err(ErrorCode::InvalidSchema,"verified test checkpoint required"))?;
                let a=artifact(tx,hash)?;
                let mut file=cas.open_verified(a)?;
                let observed=verify_file(&mut file,a.bytes,Layout::Legacy,Some(&tensor_specs(true)))?;
                if observed.frozen.to_string()!=expected_a || cursor(tx,id)?!=plan.contract.cursor {
                    return Err(err(ErrorCode::FrozenAChanged,"test checkpoint or cursor differs from the round contract"));
                }
                let finish:bool=tx.query_row("SELECT finish_after_round FROM kvalah_coordinator_cursor_v1 WHERE experiment_id=?",
                    [id],|r|r.get(0)).map_err(sql_error)?;
                let next=plan.contract.next_cursor;
                tx.execute("UPDATE kvalah_coordinator_cursor_v1 SET cursor_epoch=?,cursor_index=? WHERE experiment_id=?",
                    params![next.epoch.get(),next.index.get(),id]).map_err(sql_error)?;
                tx.execute("INSERT INTO checkpoints(hash,experiment_id,round_idx,created_at,lineage) VALUES(?,?,?,?,?)",
                    params![hash.to_string(),id,idx+1,at,record(&json!({"kind":"test_executor","parent":plan.contract.parent,
                        "round":idx,"attempt":generation}))?]).map_err(sql_error)?;
                tx.execute("UPDATE rounds SET committed_at=?,checkpoint_hash=?,eval=json_object('source','test_executor') WHERE (experiment_id,idx,attempt)=(?,?,?)",
                    params![at,hash.to_string(),id,idx,generation]).map_err(sql_error)?;
                let done=finish||idx+1>=bounds(&plan.config,"rounds",1,3)?;
                tx.execute("UPDATE experiments SET state=?,finished_at=? WHERE id=?",
                    params![if done {"COMPLETED"} else {"PAUSED"},done.then_some(at),id]).map_err(sql_error)?;
            } else if into==RoundStage::Rejected {
                tx.execute("UPDATE experiments SET state='FAILED',finished_at=? WHERE id=?",params![at,id]).map_err(sql_error)?;
            }
            tx.execute("UPDATE rounds SET state=? WHERE (experiment_id,idx,attempt)=(?,?,?)",
                params![into.db(),id,idx,generation]).map_err(sql_error)?;
            event(tx,at,("info","round.test_executor"),(Some(id),None,None),&json!({"stage":into}))?;
            experiment_status(tx,id)
        }).await
    }
}

pub(crate) fn attempt(db: &Connection, id: &str, idx: u64) -> Result<u64> {
    db.query_row(
        "SELECT attempt FROM rounds WHERE experiment_id=? AND idx=? ORDER BY attempt DESC LIMIT 1",
        params![id, idx],
        |r| r.get(0),
    )
    .map_err(sql_error)
}

fn insert_plan(db: &Connection, plan: &ExperimentPlan, idx: u64, attempt: u64) -> Result<()> {
    db.execute(
        "INSERT INTO kvalah_coordinator_plan_v1 VALUES(?,?,?,?,?)",
        params![
            plan.id.as_str(),
            idx,
            attempt,
            plan.confirmed_digest.to_string(),
            record(plan)?
        ],
    )
    .map_err(sql_error)?;
    Ok(())
}

fn open_round(
    db: &Connection,
    plan: &ExperimentPlan,
    idx: u64,
    attempt: u64,
    at: u64,
) -> Result<()> {
    let id = plan.id.as_str();
    let deadline = at.saturating_add(bounds(&plan.config, "round_deadline_s", 60, 86_400)? * 1000);
    db.execute("INSERT INTO rounds(experiment_id,idx,attempt,state,parent_hash,opened_at,deadline_at) VALUES(?,?,?,'OPEN',?,?,?)",
        params![id,idx,attempt,plan.contract.parent.to_string(),at,deadline]).map_err(sql_error)?;
    for slot in &plan.contract.slots {
        db.execute("INSERT INTO assignments(id,experiment_id,round_idx,round_attempt,slot,rows_sha,row_ids,expected_tokens,mask_checksum,state)
            VALUES(?,?,?,?,?,?,?,?,?,'open')",params![hex_id::<8>("asg-")?,id,idx,attempt,slot.slot,slot.shard.to_string(),
                record(&slot.row_ids)?,slot.tokens.get(),slot.mask_checksum.to_string()]).map_err(sql_error)?;
    }
    db.execute(
        "UPDATE experiments SET state='RUNNING',current_round=?,blocker=NULL WHERE id=?",
        params![idx, id],
    )
    .map_err(sql_error)?;
    event(
        db,
        at,
        ("info", "round.opened"),
        (Some(id), None, None),
        &json!({"round":idx,"attempt":attempt}),
    )
}

pub(crate) fn cursor(db: &Connection, id: &str) -> Result<TrainCursor> {
    let (epoch,index):(u64,u64)=db.query_row("SELECT cursor_epoch,cursor_index FROM kvalah_coordinator_cursor_v1 WHERE experiment_id=?",
        [id],|r|Ok((r.get(0)?,r.get(1)?))).map_err(sql_error)?;
    Ok(TrainCursor {
        epoch: epoch.try_into()?,
        index: index.try_into()?,
    })
}

fn experiment_status(db: &Connection, id: &str) -> Result<Value> {
    let (state, idx, run, config): (String, u64, String, String) = db
        .query_row(
            "SELECT state,current_round,run_id,config_hash FROM experiments WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map_err(sql_error)?;
    let round=db.query_row("SELECT state,attempt,checkpoint_hash,accepted,deadline_at FROM rounds WHERE experiment_id=? AND idx=? ORDER BY attempt DESC LIMIT 1",
        params![id,idx],|r|Ok((r.get::<_,String>(0)?,r.get::<_,u64>(1)?,r.get::<_,Option<String>>(2)?,
            r.get::<_,Option<String>>(3)?,r.get::<_,u64>(4)?))).optional().map_err(sql_error)?;
    let round = if let Some((state, generation, ck, accepted, deadline)) = round {
        json!({"state":state,"idx":idx,"attempt":generation,"checkpoint_hash":ck,
            "accepted":accepted.as_deref().map(decode::<Value>).transpose()?,"deadline_at":deadline})
    } else {
        Value::Null
    };
    Ok(
        json!({"id":id,"state":state,"run_id":run,"config_hash":config,"round":round,"cursor":cursor(db,id)?}),
    )
}

pub(crate) fn expire(db: &Connection, at: u64) -> Result<()> {
    db.execute(
        "UPDATE assignments SET state='open' WHERE state='leased' AND id IN
        (SELECT assignment_id FROM tasks WHERE state='leased' AND lease_expires_at<=?)",
        [at],
    )
    .map_err(sql_error)?;
    db.execute("UPDATE tasks SET state='expired',reason='lease expired' WHERE state='leased' AND lease_expires_at<=?",[at]).map_err(sql_error)?;
    Ok(())
}

fn close_leases(db: &Connection, id: &str, state: &str) -> Result<()> {
    db.execute(
        "UPDATE assignments SET state='void' WHERE experiment_id=? AND state IN ('open','leased')",
        [id],
    )
    .map_err(sql_error)?;
    db.execute(
        "UPDATE tasks SET state=?,reason='round stopped' WHERE state='leased' AND assignment_id IN
        (SELECT id FROM assignments WHERE experiment_id=?)",
        params![state, id],
    )
    .map_err(sql_error)?;
    Ok(())
}

pub(crate) fn seal(db: &Connection, id: &str, idx: u64, generation: u64, at: u64) -> Result<bool> {
    use kvalah_core::DeviceId;
    let plan = get_plan(db, id, idx, generation)?;
    let confirmed = plan.contract.confirm(plan.confirmed_digest)?;
    let (opened,deadline,state):(u64,u64,String)=db.query_row("SELECT opened_at,deadline_at,state FROM rounds WHERE (experiment_id,idx,attempt)=(?,?,?)",
        params![id,idx,generation],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(sql_error)?;
    if !matches!(state.as_str(), "OPEN" | "COLLECTING") {
        return Ok(false);
    }
    let mut stmt=db.prepare("SELECT a.slot,u.device_id,u.update_id,u.payload_sha,u.task_id,a.expected_tokens
        FROM assignments a JOIN tasks t ON a.id=t.assignment_id JOIN updates u ON u.task_id=t.task_id
        WHERE (a.experiment_id,a.round_idx,a.round_attempt)=(?1,?2,?3) AND u.state='accepted'
        UNION ALL SELECT a.slot,u.device_id,u.update_id,u.payload_sha,u.task_id,a.expected_tokens
        FROM assignments a JOIN round_reuse x ON x.assignment_id=a.id JOIN updates u ON x.update_id=u.update_id
        WHERE (a.experiment_id,a.round_idx,a.round_attempt)=(?1,?2,?3)
        ORDER BY 5").map_err(sql_error)?;
    let rows = stmt
        .query_map(params![id, idx, generation], |r| {
            Ok((
                r.get::<_, u16>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, u64>(5)?,
            ))
        })
        .map_err(sql_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql_error)?;
    let devices = rows
        .iter()
        .map(|r| r.1.parse::<DeviceId>())
        .collect::<Result<Vec<_>>>()?;
    if !confirmed.sealable(
        rows.iter().zip(&devices).map(|(r, d)| (r.0, d)),
        at,
        opened,
        deadline,
    ) {
        return Ok(false);
    }
    let accepted = rows
        .into_iter()
        .map(|(_, device, update, payload, task, weight)| {
            json!({"device_id":device,
        "update_id":update,"payload_sha":payload,"task_id":task,"weight":weight})
        })
        .collect::<Vec<_>>();
    db.execute("UPDATE rounds SET state='SEALING',sealed_at=?,accepted=? WHERE (experiment_id,idx,attempt)=(?,?,?)",
        params![at,record(&accepted)?,id,idx,generation]).map_err(sql_error)?;
    close_leases(db, id, "void")?;
    event(
        db,
        at,
        ("info", "round.sealed"),
        (Some(id), None, None),
        &json!({"accepted":accepted.len()}),
    )?;
    Ok(true)
}
