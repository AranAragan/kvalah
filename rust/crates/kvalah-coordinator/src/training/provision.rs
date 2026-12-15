use super::*;
use crate::evaluation::provision as catalog;
use kvalah_core::TrainCursor;
use kvalah_fusion::{
    dataset::{MAX_PAYLOAD, Selection, select_for_evaluation, train_window},
    evaluation::Split,
    registry::{ExpertVersion, Registry, Status, WeightStorage},
    round::{self, Binding, CursorBudget, DataRound, Partition, Planner, Preview, WorkerSnapshot},
};
use kvalah_storage::Artifact;
use std::io::{Cursor, Read};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TrainingRequest {
    pub id: String,
    pub expert_id: String,
    pub dataset_id: String,
    pub workers: Vec<DeviceId>,
    pub epochs: u64,
    pub rounds: u64,
    pub token_budget: u64,
    pub partition: Partition,
    pub adaptive: bool,
    pub allow_waiting: bool,
}

struct Materials {
    request: TrainingRequest,
    head: u64,
    base: ExpertVersion,
    file: StreamLayout,
    data: DataRound,
    validation: Selection,
    encoding: Option<Sha256Digest>,
    train_count: usize,
    from: TrainCursor,
    end_epoch: u64,
    profile: String,
    generation: u64,
    previous: Option<Value>,
}

struct Plans {
    preview: Preview,
    config: Value,
}

struct ModelBinding {
    layout: memory::ModelLayout,
    digest: Sha256Digest,
    variant: String,
    backend: memory::Backend,
}

pub(super) fn can_continue(config: &Value) -> bool {
    let plan = &config["plan"];
    config["lastEvaluated"]["passed"] == true
        && config["round"]
            .as_u64()
            .zip(plan["rounds"].as_u64())
            .is_some_and(|(round, limit)| round < limit)
        && plan["tokens"]
            .as_u64()
            .zip(plan["tokenBudget"].as_u64())
            .is_some_and(|(tokens, budget)| tokens < budget)
}

impl Coordinator {
    pub async fn desktop_size_expert(
        &self,
        spec: Spec,
        profile: String,
        context: u64,
    ) -> Result<Vec<Value>> {
        let clock = self.clock.clone();
        self.training_write(move|db,coord|{
            let at=clock();
            let mut stmt=coord.prepare("SELECT id,alias FROM devices WHERE state='active' ORDER BY id LIMIT 256").map_err(sql_error)?;
            let mut workers=Vec::new();
            for row in stmt.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).map_err(sql_error)? {
                let (id,alias)=row.map_err(sql_error)?;
                let id:DeviceId=id.parse()?;
                let d=Device::get(coord,&id,false)?;
                let model=match model_binding(coord,&d,&spec,&profile) {
                    Ok(model)=>model,
                    Err(e) if matches!(e.code,ErrorCode::ModelUnverified|ErrorCode::InvalidSchema) => continue,
                    Err(e)=>return Err(e),
                };
                let req=memory::Request{expert:&spec,backend:model.backend,model:model.digest,layout:model.layout,
                    steps:spec.training.local_steps,context,mask:None,weight_bytes:spec.bytes.saturating_add(64*1024),
                    train_bytes:(spec.training.local_steps*spec.training.grad_accum*(context*12+100)).min(MAX_PAYLOAD as u64),result_bytes:spec.bytes};
                let survey=snapshot(coord,&id,&d,at)?;
                let calibration=if req.backend==memory::Backend::Mlx {
                    memory::mlx_profile(&req,&survey).ok().map(|p|calibrated(db,&d,&id,&p,at)).transpose()?.flatten()
                }else{None};
                let busy=active(db,&id,at)?||other_load(db,coord,&id,at)?;
                let fit=memory::assess(&req,&survey,calibration.as_ref().map(|(c,t)|(c,*t)),at.try_into()?,busy,None)?;
                if fit.code.is_none(){workers.push(json!({"device_id":id,"alias":alias,"backend":req.backend,
                    "required":fit.required,"available":fit.available,"calibrated":calibration.is_some()}));}
            }
            Ok(workers)
        }).await
    }

    pub async fn fusion_training_preview(&self, input: TrainingRequest) -> Result<Value> {
        self.training_ready()?;
        let materials = self.prepare_training(input, None).await?;
        let clock = self.clock.clone();
        self.training_write(move |tx, coord| {
            let plan = plan(tx, coord, &materials, clock())?;
            let mut preview = value(&plan.preview)?;
            preview["preview_id"] = json!(materials.request.id);
            preview["contract_sha256"] = json!(plan.preview.digest());
            Ok(preview)
        })
        .await
    }

    pub async fn start_fusion_training(
        &self,
        input: TrainingRequest,
        approve: Sha256Digest,
    ) -> Result<Value> {
        self.training_ready()?;
        let query = input.clone();
        if let Some(existing)=self.store.read(Store::Fusion,move|tx|{
            let prior=tx.query_row("SELECT r.expert,r.status,r.config,c.sha256 FROM runs r JOIN kvalah_rust_fusion_runs_v1 native USING(id)
                JOIN fusion_round_contracts_v1 c ON c.id=? WHERE r.id=?",
                params![format!("{}:1",query.id),query.id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?))).optional().map_err(sql_error)?;
            prior.map(|(expert,status,config,digest)|{
                let f:Value=decode(&config)?;
                if expert!=query.expert_id||digest!=approve.to_string()||f["devices"]!=json!(query.workers)
                    ||f["dataset"]!=query.dataset_id||f["plan"]["epochs"]!=query.epochs||f["plan"]["rounds"]!=query.rounds
                    ||f["plan"]["tokenBudget"]!=query.token_budget||f["plan"]["partition"]!=value(&query.partition)?
                    ||f["plan"]["adaptive"]!=query.adaptive {
                    return Err(err(ErrorCode::Conflict,"Fusion round ID already belongs to another contract"));
                }
                Ok(json!({"id":query.id,"status":status,"round":f["round"]}))
            }).transpose()
        })?.resolve().await?{return Ok(existing);}
        let materials = self.prepare_training(input, None).await?;
        self.persist_training(materials, Some(approve)).await
    }

    pub(super) async fn resume_training_planning(&self) -> Result<()> {
        let at = self.now();
        let next = self
            .store
            .read(Store::Fusion, move |tx| {
                tx.query_row(
                    "SELECT r.id FROM runs r JOIN kvalah_rust_fusion_runs_v1 f USING(id)
                WHERE r.status='VALIDATED' AND json_extract(r.config,'$.nextRoundDue')<=?
                ORDER BY json_extract(r.config,'$.nextRoundDue'),r.created,r.rowid LIMIT 1",
                    [at],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(sql_error)
            })?
            .resolve()
            .await?;
        if let Some(id) = next {
            self.continue_training_if_ready(&id).await?;
        }
        Ok(())
    }

    pub(super) async fn continue_training_if_ready(&self, id: &str) -> Result<Option<Value>> {
        let _planner = self.fusion_planner.lock().await;
        let lookup = id.to_owned();
        let at = self.now();
        let next = self
            .store
            .read(Store::Fusion, move |tx| {
                let r = active_run(tx, &lookup)?;
                let plan = &r.config["plan"];
                if r.status != "VALIDATED"
                    || !can_continue(&r.config)
                    || r.config["nextRoundDue"].as_u64().is_none_or(|due| due > at)
                {
                    return Ok(None);
                }
                let req = TrainingRequest {
                    id: r.id,
                    expert_id: r.expert,
                    dataset_id: safe(&r.config["dataset"])?,
                    workers: safe(&r.config["devices"])?,
                    epochs: safe(&plan["epochs"])?,
                    rounds: safe(&plan["rounds"])?,
                    token_budget: safe(&plan["tokenBudget"])?,
                    partition: safe(&plan["partition"])?,
                    adaptive: plan["adaptive"] == true,
                    allow_waiting: true,
                };
                Ok(Some((req, r.config)))
            })?
            .resolve()
            .await?;
        let Some((request, prior)) = next else {
            return Ok(None);
        };
        let attempt = async {
            let materials = self.prepare_training(request, Some(prior)).await?;
            self.persist_training(materials, None).await
        }
        .await;
        match attempt {
            Ok(next) => Ok(Some(next)),
            Err(e) if e.code == ErrorCode::DatasetRequired => {
                let owned = id.to_owned();
                self.training_write(move|tx,_|{
                    tx.execute("UPDATE runs SET config=json_remove(config,'$.nextRoundDue') WHERE id=? AND status='VALIDATED'",[&owned]).map_err(sql_error)?;
                    Ok(None)
                }).await
            }
            Err(e)
                if matches!(
                    e.code,
                    ErrorCode::Paused
                        | ErrorCode::RuntimeRequired
                        | ErrorCode::PreflightFailed
                        | ErrorCode::ModelUnverified
                        | ErrorCode::RuntimeMismatch
                        | ErrorCode::Revoked
                        | ErrorCode::PendingApproval
                ) =>
            {
                let owned = id.to_owned();
                self.training_write(move|tx,_|{
                    tx.execute("UPDATE runs SET failure='NEXT_ROUND_NOT_SEALED',config=json_set(config,'$.nextRoundDue',?) WHERE id=? AND status='VALIDATED'",
                        params![at.saturating_add(30_000),owned]).map_err(sql_error)?;
                    Ok(Some(json!({"id":owned,"status":"VALIDATED","failure":"NEXT_ROUND_NOT_SEALED","code":e.code})))
                }).await
            }
            Err(e) => Err(e),
        }
    }

    async fn persist_training(
        &self,
        mut materials: Materials,
        approve: Option<Sha256Digest>,
    ) -> Result<Value> {
        for task in &mut materials.data.tasks {
            let bytes = std::mem::take(&mut task.payload);
            self.store
                .publish_fusion(
                    Artifact {
                        sha256: task.train.sha256,
                        bytes: task.train.bytes as u64,
                    },
                    Cursor::new(bytes),
                )?
                .resolve()
                .await?;
        }
        let raw = std::mem::take(&mut materials.validation.bytes);
        let validation = sha256(&raw);
        self.store
            .publish_fusion(
                Artifact {
                    sha256: validation,
                    bytes: raw.len() as u64,
                },
                Cursor::new(raw),
            )?
            .resolve()
            .await?;
        let clock = self.clock.clone();
        self.training_write(move |tx, coord| {
            let at = clock();
            let m = materials;
            let mut planned = plan(tx, coord, &m, at)?;
            let approve=approve.unwrap_or_else(||planned.preview.digest());
            let contract = planned
                .preview
                .confirm(approve, at, m.request.allow_waiting)?;
            let pinned = value(&contract)?;
            let mut base = pinned.clone();
            let object = base.as_object_mut().expect("controlled plan");
            object.remove("sha256");
            object.remove("expires");
            let expert: (String, u64) = tx
                .query_row(
                    "SELECT status,version FROM experts WHERE id=?",
                    [&m.base.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(sql_error)?;
            if expert.1 != m.head
                || !matches!(
                    expert.0.as_str(),
                    "READY" | "VALIDATED" | "REJECTED" | "PUBLISHED"
                )
            {
                return Err(err(
                    ErrorCode::Stale,
                    "expert head changed before confirmation",
                ));
            }
            planned.config["validation"] = json!(validation);
            planned.config["validationContract"]["rows_sha256"] = json!(validation);
            planned.config["contract"] = pinned;
            let id = m.request.id;
            let round_id = planned.config["contract"]["id"]
                .as_str()
                .ok_or_else(|| err(ErrorCode::InvalidSchema, "round identity missing"))?;
            if let Some(prior)=&m.previous{
                let former:Sha256Digest=safe(&prior["lastAccepted"]["sha256"])?;
                if tx.execute("UPDATE runs SET status='RUNNING',config=?,failure=NULL WHERE id=? AND status='VALIDATED' AND checkpoint=?",
                    params![record(&planned.config)?,id,former.to_string()]).map_err(sql_error)?!=1{
                    return Err(err(ErrorCode::Stale,"prior Quality Gate or generation changed"));
                }
            }else{
                tx.execute("INSERT INTO runs VALUES(?,?,?,'RUNNING',?,NULL,NULL)",params![id,m.base.id,record(&planned.config)?,at]).map_err(sql_error)?;
            }
            tx.execute(
                "INSERT INTO fusion_round_contracts_v1 VALUES (?,?,?,?,?)",
                params![
                    round_id,
                    id,
                    approve.to_string(),
                    planned.config["contract"]["expires"].as_u64(),
                    record(&base)?
                ],
            )
            .map_err(sql_error)?;
            tx.execute(
                "INSERT INTO kvalah_rust_fusion_runs_v1 VALUES (?,?) ON CONFLICT(id) DO UPDATE SET contract=excluded.contract",
                params![id, round_id],
            )
            .map_err(sql_error)?;
            tx.execute(
                "UPDATE experts SET status='TRAINING' WHERE id=?",
                [&m.base.id],
            )
            .map_err(sql_error)?;
            tx.execute(
                "INSERT INTO expert_events(expert,status,created) VALUES (?,'TRAINING',?)",
                params![m.base.id, at],
            )
            .map_err(sql_error)?;
            Ok(json!({"id":id,"status":"RUNNING","round":m.generation,"contract":planned.config["contract"]}))
        })
        .await
    }

    async fn prepare_training(
        &self,
        request: TrainingRequest,
        previous: Option<Value>,
    ) -> Result<Materials> {
        if !crate::api::uuid(&request.id)
            || !(1..=3).contains(&request.workers.len())
            || request
                .workers
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != request.workers.len()
            || !(1..=1000).contains(&request.epochs)
            || !(1..=10_000).contains(&request.rounds)
            || !(1..=MAX_SAFE_INTEGER).contains(&request.token_budget)
        {
            return Err(err(
                ErrorCode::InvalidSchema,
                "invalid controlled training request",
            ));
        }
        let registry = Registry::new(self.store.clone());
        let head = registry.get(request.expert_id.clone(), None).await?;
        let base = registry.training_base(request.expert_id.clone()).await?;
        let cp = base.checkpoint.as_ref().ok_or_else(|| {
            err(
                ErrorCode::CheckpointIncompatible,
                "initialize expert weights before confirming a controlled round",
            )
        })?;
        if !matches!(
            head.status,
            Status::Ready | Status::Validated | Status::Rejected | Status::Published
        ) {
            return Err(err(
                ErrorCode::Conflict,
                "expert already has an active run or is archived",
            ));
        }
        let from = registry
            .accepted_cursor(base.id.clone(), Some(base.version))
            .await?
            .ok_or_else(|| {
                err(
                    ErrorCode::CheckpointIncompatible,
                    "accepted Train cursor is unknown",
                )
            })?;
        let dataset = request.dataset_id.clone();
        let (manifest, pin) = self
            .read(move |db| {
                db.query_row(
                    "SELECT manifest,manifest_hash FROM datasets WHERE id=?",
                    [dataset],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .map_err(sql_error)
            })
            .await?;
        let manifest: Value = decode(&manifest)?;
        let pin: Sha256Digest = pin.parse()?;
        if pin != base.spec.dataset_sha256 {
            return Err(err(
                ErrorCode::DatasetInvalid,
                "expert does not pin this Train dataset",
            ));
        }
        let profile = manifest["profile_id"]
            .as_str()
            .ok_or_else(|| err(ErrorCode::ModelUnverified, "dataset model profile missing"))?
            .to_owned();
        let train_count = manifest["split_counts"]["train"]
            .as_u64()
            .filter(|n| *n <= 100_000)
            .ok_or_else(|| err(ErrorCode::DatasetInvalid, "invalid Train split count"))?
            as usize;
        if from.index.get() > train_count as u64 {
            return Err(err(
                ErrorCode::Stale,
                "Train cursor exceeds the registered split",
            ));
        }
        let quorum = request.workers.len();
        let grad_accum = base.spec.training.grad_accum as usize;
        let local_steps = base.spec.training.local_steps as usize;
        let initial_epoch = from.epoch.get()
            + u64::from(train_count - (from.index.get() as usize) < quorum * grad_accum);
        let (generation, end_epoch, used) = if let Some(prior) = &previous {
            if prior["lastAccepted"]["sha256"] != json!(cp.hash)
                || prior["acceptedPosition"] != json!(from)
            {
                return Err(err(
                    ErrorCode::Stale,
                    "accepted checkpoint or Train cursor changed",
                ));
            }
            let generation = prior["round"]
                .as_u64()
                .filter(|n| *n < request.rounds)
                .ok_or_else(|| {
                    err(
                        ErrorCode::DatasetRequired,
                        "controlled round budget exhausted",
                    )
                })?
                + 1;
            (
                generation,
                safe(&prior["plan"]["endEpoch"])?,
                safe(&prior["plan"]["tokens"])?,
            )
        } else {
            let end = initial_epoch
                .checked_add(request.epochs)
                .filter(|n| *n <= MAX_SAFE_INTEGER)
                .ok_or_else(|| err(ErrorCode::InvalidSchema, "epoch budget overflow"))?;
            (1, end, 0)
        };
        let budget = CursorBudget {
            end_epoch,
            token_budget: request.token_budget,
            tokens: used,
        };
        let step_caps = if request.adaptive {
            let ids = request.workers.clone();
            let expert = base.id.clone();
            Some(self.store.read(Store::Fusion,move|db|{
                let mut prepared=db.prepare("SELECT l.result FROM leases l JOIN runs r ON r.id=l.run
                    WHERE r.expert=? AND l.device=? AND l.state='committed' ORDER BY l.rowid DESC LIMIT 1").map_err(sql_error)?;
                let mut sizes=Vec::new();
                for id in ids{
                    let raw=prepared.query_row(params![expert,id.as_str()],|r|r.get::<_,String>(0)).optional().map_err(sql_error)?;
                    let observation:Value=raw.map(|v|decode(&v)).transpose()?.unwrap_or_default();
                    let wall=observation["telemetry"]["wall_ms"].as_f64().unwrap_or_default();
                    let steps=observation["training"]["local_steps"].as_u64().unwrap_or(0) as usize;
                    sizes.push(round::adaptive_step_cap(local_steps,wall,steps,TTL as f64));
                }
                Ok(sizes)
            })?.resolve().await?)
        } else {
            None
        };
        let tokenizer = base.spec.base.tokenizer_sha256;
        let encoding = kvalah_fusion::dataset::encoding(&manifest)?;
        if encoding.is_some()
            && (manifest["tokenizer_contract"]["model"]["revision"] != base.spec.base.revision
                || manifest["tokenizer_contract"]["model"]["files_digest"]
                    != json!(base.spec.base.backbone_sha256))
        {
            return Err(err(
                ErrorCode::TokenMismatch,
                "training tokenizer does not belong to pinned backbone",
            ));
        }
        let cas = self.cas.clone();
        let mut parent = registry.open_checkpoint(&base).await?;
        let automatic = self.automatic_transport.load(Ordering::Acquire);
        let unmeasured = if automatic {
            kvalah_transport::traffic::AUTOMATIC_START_PART_BYTES
        } else {
            4 << 20
        };
        let preferred = if request.adaptive || automatic {
            let devices = request.workers.clone();
            let at = self.now();
            self.read(move |db| {
                devices.iter().try_fold(4_u64 << 20, |part, id| {
                    let q = Device::get(db, id, false)?.network_quality(at);
                    Ok(part.min(q.measured_part_bytes().unwrap_or(unmeasured)))
                })
            })
            .await?
        } else {
            4 << 20
        };
        let (validation, data, file) = tokio::task::spawn_blocking(move || {
            let read = |digest| read_shard(&cas, digest);
            let validation = select_for_evaluation(&manifest, pin, Split::Validation, read)?;
            if validation.tokenizer != tokenizer {
                return Err(err(
                    ErrorCode::DatasetInvalid,
                    "Train and model tokenizer hashes differ",
                ));
            }
            let planner = Planner {
                context: validation.context,
                quorum,
                local_steps,
                grad_accum,
                budget,
                position: from,
                dataset_sha256: pin,
                step_caps,
            };
            let data = round::plan_encoded(&planner, train_count, encoding, |start, count| {
                train_window(&manifest, start, count, read)
            })?
            .ok_or_else(|| {
                err(
                    ErrorCode::DatasetRequired,
                    "Train budget cannot fill one optimizer step per Worker",
                )
            })?;
            let file = StreamLayout::index_preferred(&mut parent, 32 << 30, preferred)?;
            Ok::<_, KvalahError>((validation, data, file))
        })
        .await
        .map_err(|_| err(ErrorCode::Unavailable, "controlled round planning stopped"))??;
        if file.sha256 != cp.hash {
            return Err(err(
                ErrorCode::HashMismatch,
                "controlled parent has changed",
            ));
        }
        Ok(Materials {
            request,
            head: head.version,
            base,
            file,
            data,
            validation,
            encoding,
            train_count,
            from,
            end_epoch,
            profile,
            generation,
            previous,
        })
    }
}

fn read_shard(cas: &ReadCas, hash: Sha256Digest) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    cas.open_digest(hash, MAX_PAYLOAD as u64)?
        .read_to_end(&mut bytes)
        .map_err(|_| {
            err(
                ErrorCode::Unavailable,
                "could not read a pinned dataset shard",
            )
        })?;
    Ok(bytes)
}

fn plan(tx: &Connection, coord: &Connection, m: &Materials, at: u64) -> Result<Plans> {
    let e = &m.base;
    let cp = e.checkpoint.as_ref().expect("verified parent");
    let workforce = m
        .request
        .workers
        .iter()
        .map(|id| Device::get(coord, id, false))
        .collect::<Result<Vec<_>>>()?;
    let binding = workforce
        .iter()
        .map(|d| model_binding(coord, d, &e.spec, &m.profile))
        .collect::<Result<Vec<_>>>()?;
    let observations = m
        .request
        .workers
        .iter()
        .zip(&workforce)
        .map(|(id, d)| snapshot(coord, id, d, at))
        .collect::<Result<Vec<_>>>()?;
    let weight = value(&m.file)?;
    let at_time = Timestamp::try_from(at)?;
    let measure = |slot: usize, mask: Option<&[String]>, result: u64| -> Result<memory::Decision> {
        let task = &m.data.tasks[slot];
        let model = &binding[slot];
        let d = &workforce[slot];
        let id = &m.request.workers[slot];
        let r = memory::Request {
            expert: &e.spec,
            backend: model.backend,
            model: model.digest,
            context: m.validation.context as u64,
            steps: task.steps as u64,
            layout: model.layout,
            mask,
            train_bytes: task.train.bytes as u64,
            weight_bytes: m.file.bytes,
            result_bytes: result,
        };
        let proof = if model.backend == memory::Backend::Mlx {
            memory::mlx_profile(&r, &observations[slot])
                .ok()
                .map(|p| calibrated(tx, d, id, &p, at))
                .transpose()?
                .flatten()
        } else {
            None
        };
        let busy = active(tx, id, at)? || other_load(tx, coord, id, at)?;
        memory::assess(
            &r,
            &observations[slot],
            proof.as_ref().map(|(c, t)| (c, *t)),
            at_time,
            busy,
            None,
        )
    };
    let parts = if m.request.partition == Partition::Layers {
        let speeds = observations
            .iter()
            .map(|d| d["metrics"]["tokens_per_s"].as_f64().unwrap_or(1.0))
            .collect::<Vec<_>>();
        let placed = round::partition_layers(&e.spec, &speeds, |slot, partial| {
            let a = measure(slot, Some(&partial.parameter_mask), partial.result_bytes)?;
            if a.code.is_some() {
                return Ok(None);
            }
            let ratio = |key: &str| {
                a.required[key].as_f64().unwrap_or_default()
                    / a.available[key].as_f64().unwrap_or(1.0).max(1.0)
            };
            Ok(Some(ratio("ram_bytes").max(ratio("vram_bytes"))))
        })?
        .ok_or_else(|| {
            err(
                ErrorCode::PreflightFailed,
                "no safe layer placement covers all controlled slots",
            )
        })?;
        Some(placed)
    } else {
        None
    };
    let mut registry = Vec::new();
    let mut tasks = Vec::new();
    for (slot, id) in m.request.workers.iter().enumerate() {
        let d = &workforce[slot];
        let b = &binding[slot];
        let mut task = value(&m.data.tasks[slot])?;
        let part = parts.as_ref().map(|p| &p[slot]);
        let assessment = measure(
            slot,
            part.map(|p| p.parameter_mask.as_slice()),
            part.map_or(e.spec.bytes, |p| p.result_bytes),
        )?;
        let backend = value(&b.backend)?;
        registry.push(WorkerSnapshot {
            device_id: id.clone(),
            backend: backend.as_str().map(str::to_owned),
            model_variant: Some(b.variant.clone()),
            model_sha256: Some(b.digest),
            runtime: (!d.caps["runtime_check"]["evidence"].is_null())
                .then(|| d.caps["runtime_check"]["evidence"].clone()),
            checked_at: d.caps["runtime_check"]["checked_at"].as_u64(),
            alias: None,
            decision: decision(
                assessment.code.unwrap_or("ELIGIBLE"),
                None,
                id,
                at,
                Some(&assessment),
            ),
        });
        task["parameter_mask"] = json!(part.map(|p| &p.parameter_mask));
        task["result_bytes"] = json!(part.map_or(e.spec.bytes, |p| p.result_bytes));
        tasks.push(task);
    }
    let mut weight = weight;
    weight["kind"] = json!("expert");
    weight["source"] = json!(cp.hash);
    if e.spec.storage == WeightStorage::File {
        weight["stream"] = json!(true);
    }
    let r = round::preview(
        Binding {
            id: format!("{}:{}", m.request.id, m.generation),
            parent: cp.hash,
            parent_version: e.version,
            dataset_sha256: e.spec.dataset_sha256,
            context: m.validation.context,
            partition: m.request.partition,
            workers: m.request.workers.clone(),
            parameter_masks: parts.map(|v| v.into_iter().map(|p| p.parameter_mask).collect()),
        },
        &m.data,
        &registry,
    )?;
    let mut config = json!({"devices":m.request.workers,"group":"lan","modelDigest":e.spec.base.backbone_sha256,
        "backend":binding.first().map(|b|b.backend),"modelLayout":binding.first().map(|b|b.layout),"maxLength":m.validation.context,
        "modelVariants":binding.iter().map(|b|json!({"backend":b.backend,"digest":b.digest})).collect::<Vec<_>>(),
        "dataset":m.request.dataset_id,"trainCount":m.train_count,"quorum":m.request.workers.len(),"round":m.generation,
        "registryHead":m.head,"initialPosition":m.data.position,"branch":e.branch,"optimizerState":"reset_per_job","controlled":true,
        "requireRuntime":true,"allowWaiting":m.request.allow_waiting,"acceptedPosition":m.from,"acceptedRounds":0,
        "lastAccepted":cp.assessment.as_ref().filter(|a|a["passed"]==true).map(|_|json!({"version":e.version,"sha256":cp.hash})),
        "validation":null,"validationContract":{"rows_sha256":null,"split":"validation","dataset_sha256":e.spec.dataset_sha256,
            "tokenizer_sha256":m.validation.tokenizer,"control_model_sha256":e.spec.base.backbone_sha256,
            "supervised_tokens":m.validation.tokens,"max_length":m.validation.context,"metric":"nll","min_relative_improvement":0.01,
            "optimizer":e.spec.training,"aggregation":"fedavg","partition":m.request.partition},
        "plan":{"rounds":m.request.rounds,"epochs":m.request.epochs,"tokens":0,"tokenBudget":m.request.token_budget,
            "adaptive":m.request.adaptive,"partition":m.request.partition,"sampling":"sequential","endEpoch":m.end_epoch},
        "tasks":tasks,"tokens":m.data.tokens,"position":m.data.position,"next":m.data.next,"weight":weight,"parent":cp.hash,"parentVersion":e.version});
    if let Some(encoding) = m.encoding {
        config["tokenizer_contract_sha256"] = json!(encoding);
    }
    if let Some(previous) = &m.previous {
        for key in [
            "initialPosition",
            "acceptedRounds",
            "lastAccepted",
            "lastEvaluated",
            "bestValidated",
            "latestCommitted",
            "committedPosition",
        ] {
            config[key] = previous[key].clone();
        }
        config["plan"]["tokens"] = previous["plan"]["tokens"].clone();
    }
    Ok(Plans { preview: r, config })
}

fn model_binding(coord: &Connection, d: &Device, e: &Spec, profile: &str) -> Result<ModelBinding> {
    let backend: memory::Backend = safe(&d.caps["backend"])?;
    let variant = match backend {
        memory::Backend::Cuda => "cuda-nf4",
        memory::Backend::Mlx => "mlx-4bit",
        memory::Backend::TorchCpuTest => "cpu-test",
    };
    let denied = || {
        err(
            ErrorCode::ModelUnverified,
            "Worker model does not match the approved registry",
        )
    };
    let (digest, layout) = if backend == memory::Backend::TorchCpuTest {
        if profile != kvalah_protocol::legacy::TEST_PROFILE {
            return Err(denied());
        }
        let model=coord.query_row("SELECT files_digest FROM model_variants WHERE profile_id=? AND variant_id='cpu-test' AND provenance='verified'",
            [profile],|r|r.get::<_,String>(0)).optional().map_err(sql_error)?.ok_or_else(denied)?;
        (model.parse()?, memory::ModelLayout::default())
    } else {
        if profile != "ministral3b-ffa-r8-v1" {
            return Err(denied());
        }
        let official = catalog::model(coord, "cuda-nf4")?;
        catalog::official(&official)?;
        if official.digest != e.base.backbone_sha256
            || official.manifest["pinned"]["source_revision"] != e.base.revision
        {
            return Err(denied());
        }
        let digest = if backend == memory::Backend::Mlx {
            let mlx = catalog::model(coord, "mlx-4bit")?;
            catalog::conversion(&mlx)?;
            mlx.digest
        } else {
            official.digest
        };
        let architecture = &official.manifest["architecture"];
        (
            digest,
            memory::ModelLayout {
                text_parameters: architecture["text_parameters"].as_u64(),
                vocab: architecture["vocab_size"].as_u64(),
                intermediate: architecture["intermediate_size"].as_u64(),
            },
        )
    };
    if !d.caps["variants"].as_array().is_some_and(|v| {
        v.iter().any(|entry| {
            entry["files_digest"] == json!(digest)
                && entry["variant_id"] == variant
                && entry["profile_id"] == profile
        })
    }) {
        return Err(denied());
    }
    Ok(ModelBinding {
        backend,
        digest,
        variant: variant.into(),
        layout,
    })
}

pub(super) fn all_ready(
    tx: &Connection,
    coord: &Connection,
    round: &Round,
    current: &DeviceId,
    at: u64,
) -> Result<bool> {
    for (slot, worker) in round.config["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        if worker == current.as_str() {
            continue;
        }
        let id: DeviceId = safe(worker)?;
        let d = match Device::get(coord, &id, false) {
            Ok(d) => d,
            Err(e)
                if matches!(
                    e.code,
                    ErrorCode::Unauthorized | ErrorCode::PendingApproval | ErrorCode::Revoked
                ) =>
            {
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        let busy = active(tx, &id, at)? || other_load(tx, coord, &id, at)?;
        if admit(
            tx,
            coord,
            round,
            slot,
            Check {
                point: (&id, &d, at),
                worker_budget: None,
                busy,
            },
        )?
        .code
        .is_some()
        {
            return Ok(false);
        }
    }
    Ok(true)
}
