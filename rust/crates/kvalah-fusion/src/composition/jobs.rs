use super::*;
use kvalah_storage::FusionFeature;

#[derive(Debug, Serialize, Deserialize)]
pub struct JobSpec {
    #[serde(flatten)]
    pub recipe: Recipe,
    #[serde(rename = "fitLoop")]
    pub fit_loop: bool,
    pub steps: u64,
    pub lr: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Router,
    Loop,
    Validation,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Router => "router",
            Self::Loop => "loop",
            Self::Validation => "validation",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Progress {
    pub ordinal: u64,
    pub stage: Stage,
    pub state: String,
    pub result: Option<Value>,
    pub failure: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Job {
    pub id: String,
    pub spec: JobSpec,
    pub spec_hash: Sha256Digest,
    pub state: String,
    pub created: u64,
    pub candidate: Option<Sha256Digest>,
    pub stages: Vec<Progress>,
}

pub struct Attempt {
    job: String,
    ordinal: u64,
    stage: Stage,
    generation: u64,
}

#[derive(Clone)]
pub struct Queue {
    store: Storage,
}

impl Queue {
    /// Use on Coordinator startup before scheduling any composition work.
    pub async fn restore(store: Storage) -> Result<Self> {
        store
            .activate_fusion(FusionFeature::Composition)?
            .resolve()
            .await?;
        store.transaction(Store::Fusion,|db|{
            db.execute_batch("CREATE TABLE IF NOT EXISTS kvalah_rust_composition_attempts_v1(
                    run TEXT NOT NULL, ordinal INTEGER NOT NULL, generation INTEGER NOT NULL,
                    PRIMARY KEY(run,ordinal),FOREIGN KEY(run,ordinal) REFERENCES fusion_composition_stages(run,ordinal));
                UPDATE fusion_composition_stages SET state='QUEUED' WHERE state='RUNNING';
                UPDATE fusion_composition_runs SET state='QUEUED' WHERE state='RUNNING';").map_err(sql_error)
        })?.resolve().await?;
        Ok(Self { store })
    }

    pub async fn enqueue(&self, id: String, spec: JobSpec, at: Timestamp) -> Result<Job> {
        spec.recipe.validate()?;
        if id.is_empty()
            || id.len() > 128
            || !(1..=10_000).contains(&spec.steps)
            || !(spec.lr > 0.0 && spec.lr <= 1.0)
            || spec.fit_loop && spec.recipe.loop_config.passes <= 1
        {
            return Err(error(
                ErrorCode::InvalidSchema,
                "invalid compositional training plan",
            ));
        }
        let digest = sha256(&canonical(&spec, LIMIT)?);
        self.store
            .transaction(Store::Fusion, move |db| {
                let existing: Option<String> = db
                    .query_row(
                        "SELECT id FROM fusion_composition_runs WHERE spec_hash=?
                AND state IN ('QUEUED','RUNNING','PAUSED','DONE') ORDER BY created DESC LIMIT 1",
                        [digest.to_string()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(sql_error)?;
                if let Some(existing) = existing {
                    return job(db, &existing);
                }
                experts(db, &spec.recipe)?;
                db.execute(
                    "INSERT INTO fusion_composition_runs VALUES(?,?,?,'QUEUED',?,NULL)",
                    params![id, encode(&spec)?, digest.to_string(), at.get()],
                )
                .map_err(sql_error)?;
                let sequence = [
                    (Stage::Router, spec.recipe.router.mode == Routing::Token),
                    (Stage::Loop, spec.fit_loop),
                    (Stage::Validation, true),
                ];
                for (ordinal, (stage, _)) in sequence
                    .into_iter()
                    .filter(|(_, enabled)| *enabled)
                    .enumerate()
                {
                    db.execute(
                        "INSERT INTO fusion_composition_stages VALUES (?,?,?,'QUEUED',NULL,NULL)",
                        params![id, ordinal, stage.name()],
                    )
                    .map_err(sql_error)?;
                }
                job(db, &id)
            })?
            .resolve()
            .await
    }

    pub async fn get(&self, id: String) -> Result<Job> {
        self.store
            .read(Store::Fusion, move |db| job(db, &id))?
            .resolve()
            .await
    }

    pub async fn list(&self) -> Result<Vec<Job>> {
        self.store
            .read(Store::Fusion, |db| {
                let mut stmt = db
                    .prepare(
                        "SELECT id FROM fusion_composition_runs ORDER BY created DESC,id LIMIT 128",
                    )
                    .map_err(sql_error)?;
                stmt.query_map([], |row| row.get::<_, String>(0))
                    .map_err(sql_error)?
                    .map(|row| job(db, &row.map_err(sql_error)?))
                    .collect()
            })?
            .resolve()
            .await
    }

    pub async fn next(&self, model: Sha256Digest) -> Result<Option<Job>> {
        self.store.read(Store::Fusion,move|db|{
            let mut stmt=db.prepare("SELECT id FROM fusion_composition_runs WHERE state='QUEUED' ORDER BY created,rowid LIMIT 128").map_err(sql_error)?;
            let ids=stmt.query_map([],|r|r.get::<_,String>(0)).map_err(sql_error)?;
            for id in ids{
                let out=job(db,&id.map_err(sql_error)?)?;
                if out.spec.recipe.base.backbone_sha256==model&&out.stages.iter().find(|s|s.state!="DONE").is_some_and(|s|s.state=="QUEUED"){
                    return Ok(Some(out));
                }
            }
            Ok(None)
        })?.resolve().await
    }

    pub async fn begin(&self, id: String, ordinal: u64) -> Result<Attempt> {
        self.store.transaction(Store::Fusion,move|db|{
            let run=job(db,&id)?;
            let stage=run.stages.iter().find(|s|s.state!="DONE").filter(|s|s.ordinal==ordinal&&s.state=="QUEUED"&&run.state=="QUEUED")
                .ok_or_else(||error(ErrorCode::Stale,"composition stage is no longer queued"))?;
            db.execute("UPDATE fusion_composition_stages SET state='RUNNING',failure=NULL WHERE run=? AND ordinal=?",params![id,ordinal]).map_err(sql_error)?;
            db.execute("UPDATE fusion_composition_runs SET state='RUNNING' WHERE id=?",[&id]).map_err(sql_error)?;
            let generation=db.query_row("INSERT INTO kvalah_rust_composition_attempts_v1 VALUES (?,?,1)
                ON CONFLICT(run,ordinal) DO UPDATE SET generation=generation+1 RETURNING generation",params![id,ordinal],|r|r.get(0)).map_err(sql_error)?;
            Ok(Attempt{job:id,ordinal,stage:stage.stage,generation})
        })?.resolve().await
    }

    pub async fn finish(&self, attempt: Attempt, result: Value) -> Result<Job> {
        if attempt.stage != Stage::Validation {
            let digest: Sha256Digest = read_value(&result["sha256"])?;
            self.store
                .fusion_cas()?
                .resolve()
                .await?
                .open_digest(digest, WEIGHT_LIMIT)?;
        }
        self.store.transaction(Store::Fusion,move|db|{
            let run=assert_attempt(db,&attempt)?;
            let candidate=if attempt.stage==Stage::Validation{
                let digest:Sha256Digest=read_value(&result["candidate"])?;
                let composition=find(db,digest)?;
                let m=&composition.envelope["manifest"];
                let refs:Vec<ExpertRef>=read_value(&m["experts"])?;
                if composition.assessment.is_none()||canonical(&m["base"],LIMIT)?!=canonical(&run.spec.recipe.base,LIMIT)?
                    ||canonical(&refs,LIMIT)?!=canonical(&run.spec.recipe.experts,LIMIT)?
                    ||!matches_parameters(&run,m)?{
                    return Err(error(ErrorCode::Stale,"composition evaluation finished for another candidate"));
                }
                Some(digest.to_string())
            }else{
                if !result["candidate"].is_null(){return Err(error(ErrorCode::InvalidSchema,"parameter stage cannot select a candidate"));}
                None
            };
            db.execute("UPDATE fusion_composition_stages SET state='DONE',result=? WHERE run=? AND ordinal=?",
                params![encode(&result)?,attempt.job,attempt.ordinal]).map_err(sql_error)?;
            db.execute("UPDATE fusion_composition_runs SET state=?,candidate=? WHERE id=?",
                params![if candidate.is_some(){"DONE"}else{"QUEUED"},candidate,attempt.job]).map_err(sql_error)?;
            job(db,&attempt.job)
        })?.resolve().await
    }

    pub async fn fail(&self, attempt: Attempt, code: String, retry: bool) -> Result<Job> {
        if code.is_empty() || code.len() > 80 {
            return Err(error(
                ErrorCode::InvalidSchema,
                "invalid composition failure reason",
            ));
        }
        self.store.transaction(Store::Fusion,move|db|{
            assert_attempt(db,&attempt)?;
            let state=if retry{"QUEUED"}else{"FAILED"};
            db.execute("UPDATE fusion_composition_stages SET state=?,failure=? WHERE run=? AND ordinal=?",params![state,code,attempt.job,attempt.ordinal]).map_err(sql_error)?;
            db.execute("UPDATE fusion_composition_runs SET state=? WHERE id=?",params![state,attempt.job]).map_err(sql_error)?;
            job(db,&attempt.job)
        })?.resolve().await
    }

    pub async fn control(&self, id: String, action: String) -> Result<Job> {
        self.store.transaction(Store::Fusion,move|db|{
            let before=job(db,&id)?;
            let next=match (action.as_str(),before.state.as_str()){
                ("pause","QUEUED"|"RUNNING")=>"PAUSED",
                ("resume","PAUSED")=>"QUEUED",
                ("stop","QUEUED"|"RUNNING"|"PAUSED")=>"STOPPED",
                _=>return Err(error(ErrorCode::InvalidTransition,"invalid composition job command")),
            };
            if next=="PAUSED"{
                db.execute("UPDATE fusion_composition_stages SET state='QUEUED' WHERE run=? AND state='RUNNING'",[&id]).map_err(sql_error)?;
            }else if next=="STOPPED"{
                db.execute("UPDATE fusion_composition_stages SET state='CANCELLED' WHERE run=? AND state<>'DONE'",[&id]).map_err(sql_error)?;
            }
            db.execute("UPDATE fusion_composition_runs SET state=? WHERE id=?",params![next,id]).map_err(sql_error)?;
            job(db,&id)
        })?.resolve().await
    }
}

fn matches_parameters(run: &Job, manifest: &Value) -> Result<bool> {
    let mut recipe = run.spec.recipe.clone();
    for progress in &run.stages {
        let expected = match progress.stage {
            Stage::Router => &mut recipe.router.sha256,
            Stage::Loop => &mut recipe.loop_config.sha256,
            Stage::Validation => continue,
        };
        let digest = progress.result.as_ref().and_then(|r| r.get("sha256"));
        *expected = Some(read_value(digest.ok_or_else(|| {
            error(
                ErrorCode::Stale,
                "composition parameter stage has no saved output",
            )
        })?)?);
    }
    let router: Router = read_value(&manifest["router"])?;
    let loop_config: Loop = read_value(&manifest["loop"])?;
    Ok(
        canonical(&router, LIMIT)? == canonical(&recipe.router, LIMIT)?
            && canonical(&loop_config, LIMIT)? == canonical(&recipe.loop_config, LIMIT)?,
    )
}

fn assert_attempt(db: &Connection, attempt: &Attempt) -> Result<Job> {
    let valid: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM fusion_composition_stages s
        JOIN kvalah_rust_composition_attempts_v1 a USING (run,ordinal)
        JOIN fusion_composition_runs r ON r.id=s.run WHERE r.state='RUNNING' AND s.state='RUNNING'
        AND s.run=? AND s.ordinal=? AND s.stage=? AND a.generation=?)",
            params![
                attempt.job,
                attempt.ordinal,
                attempt.stage.name(),
                attempt.generation
            ],
            |r| r.get(0),
        )
        .map_err(sql_error)?;
    if !valid {
        return Err(error(
            ErrorCode::Stale,
            "composition attempt authority expired",
        ));
    }
    job(db, &attempt.job)
}

fn job(db: &Connection, id: &str) -> Result<Job> {
    let (raw, hash, state, created, candidate) = db
        .query_row(
            "SELECT spec,spec_hash,state,created,candidate FROM fusion_composition_runs WHERE id=?",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .map_err(sql_error)?;
    let spec: JobSpec = decode(&raw)?;
    let mut stmt=db.prepare("SELECT ordinal,stage,state,result,failure FROM fusion_composition_stages WHERE run=? ORDER BY ordinal").map_err(sql_error)?;
    let rows = stmt
        .query_map([id], |r| {
            Ok((
                r.get(0)?,
                r.get::<_, String>(1)?,
                r.get(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get(4)?,
            ))
        })
        .map_err(sql_error)?;
    let mut stages = Vec::new();
    for row in rows {
        let (ordinal, stage, state, result, failure) = row.map_err(sql_error)?;
        stages.push(Progress {
            ordinal,
            stage: read_value(&json!(stage))?,
            state,
            result: result.map(|s| decode(&s)).transpose()?,
            failure,
        });
    }
    Ok(Job {
        id: id.into(),
        spec,
        spec_hash: hash.parse()?,
        state,
        created,
        candidate: candidate.map(|x| x.parse()).transpose()?,
        stages,
    })
}
