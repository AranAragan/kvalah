use super::*;
use kvalah_fusion::aggregation::{self, ComputeProfile, ComputeRound, Source, Update, UpdateOrder};
use kvalah_storage::ReadCas;

#[derive(Deserialize)]
struct SealedUpdate {
    device_id: String,
    payload_sha: Sha256Digest,
    task_id: String,
    weight: u64,
}

struct SealedRound {
    index: u64,
    generation: u64,
    parent: Artifact,
    frozen: Sha256Digest,
    inputs: Vec<(SealedUpdate, Artifact)>,
    accepted: String,
}

fn source(cas: &ReadCas, item: Artifact) -> Result<Source<std::fs::File>> {
    Ok(Source {
        reader: cas.open_verified(item)?,
        bytes: item.bytes,
        sha256: item.sha256,
    })
}

fn read_round(db: &Connection, id: &str) -> Result<Option<SealedRound>> {
    let (index, state, frozen): (u64, String, String) = db
        .query_row(
            "SELECT current_round,state,frozen_a_hash FROM experiments WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(sql_error)?;
    let generation = attempt(db, id, index)?;
    let (round,parent,accepted):(String,String,Option<String>)=db.query_row(
        "SELECT state,parent_hash,accepted FROM rounds WHERE (experiment_id,idx,attempt)=(?,?,?)",
        params![id,index,generation],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).map_err(sql_error)?;
    if round == "COMMITTED" {
        return Ok(None);
    }
    if !matches!(state.as_str(), "RUNNING" | "PAUSED")
        || !matches!(round.as_str(), "SEALING" | "AGGREGATING")
    {
        return Err(err(
            ErrorCode::InvalidTransition,
            "a sealed laboratory round is required",
        ));
    }
    let plan = get_plan(db, id, index, generation)?;
    let parent_digest = parent.parse()?;
    if plan.contract.parent != parent_digest || cursor(db, id)? != plan.contract.cursor {
        return Err(err(
            ErrorCode::Stale,
            "sealed round differs from its approved parent or cursor",
        ));
    }
    let accepted = accepted.ok_or_else(|| {
        err(
            ErrorCode::InvalidSchema,
            "missing sealed round contributions",
        )
    })?;
    let items: Vec<SealedUpdate> = serde_json::from_str(&accepted).map_err(|_| {
        err(
            ErrorCode::InvalidSchema,
            "invalid sealed round contributions",
        )
    })?;
    let inputs = items
        .into_iter()
        .map(|item| {
            let binding = artifact(db, item.payload_sha)?;
            Ok((item, binding))
        })
        .collect::<Result<_>>()?;
    db.execute("UPDATE rounds SET state='AGGREGATING' WHERE (experiment_id,idx,attempt)=(?,?,?) AND state='SEALING'",
        params![id,index,generation]).map_err(sql_error)?;
    Ok(Some(SealedRound {
        index,
        generation,
        parent: artifact(db, parent_digest)?,
        frozen: frozen.parse()?,
        inputs,
        accepted,
    }))
}

impl Coordinator {
    pub fn enable_desktop_smoke(&self) {
        self.desktop_smoke_enabled
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) async fn tick_desktop_smoke(&self) -> Result<()> {
        if !self
            .desktop_smoke_enabled
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(());
        }
        let next=self.read(|db| {
            let next=db.query_row("SELECT e.id FROM experiments e JOIN rounds r ON e.id=r.experiment_id AND e.current_round=r.idx
              JOIN kvalah_coordinator_plan_v1 p ON (p.experiment_id,p.idx,p.attempt)=(r.experiment_id,r.idx,r.attempt)
              WHERE e.state='RUNNING' AND r.state IN ('SEALING','AGGREGATING')
                AND json_extract(p.plan,'$.variant')='mock'
                AND ((json_extract(e.config,'$.eval.initial')=0 AND json_extract(e.config,'$.eval.final')=0)
                  OR (json_extract(e.config,'$.desktop_smoke_request') IS NOT NULL AND json_extract(e.eval,'$.initial.status')='DONE'))
                AND json_extract(e.config,'$.eval.every')=0 ORDER BY e.created_at,e.id LIMIT 1",[],|r|r.get::<_,String>(0))
                .optional().map_err(sql_error)?;
            next.map(|id|id.parse()).transpose()
        }).await?;
        if let Some(id) = next {
            self.aggregate_compute(id).await?;
        }
        let next = self.read(|db| {
            let item = db.query_row("SELECT r.experiment_id,r.idx,r.attempt,r.checkpoint_hash FROM rounds r
                JOIN experiments e ON e.id=r.experiment_id AND e.current_round=r.idx
                JOIN kvalah_coordinator_cursor_v1 c ON c.experiment_id=e.id
                WHERE e.state='PAUSED' AND r.state='COMMITTED' AND c.finish_after_round=0 AND r.idx=0
                AND json_extract(e.config,'$.desktop_smoke_request') IS NOT NULL ORDER BY e.created_at,e.id LIMIT 1", [],
                |r| Ok((r.get::<_,String>(0)?,r.get::<_,u64>(1)?,r.get::<_,u64>(2)?,r.get::<_,String>(3)?)))
                .optional().map_err(sql_error)?;
            let Some((id, index, generation, parent)) = item else {return Ok(None);};
            let mut plan = get_plan(db, &id, index, generation)?;
            let mut contract: RoundContract = decode(&record(&plan.config["desktop_smoke_next_round"])?)?;
            contract.parent = parent.parse()?;
            let verified = contract.preview()?;
            plan.contract = verified.contract().clone();
            plan.confirmed_digest = verified.digest();
            Ok(Some(plan))
        }).await?;
        if let Some(plan) = next {
            match self.continue_round(plan).await {
                Err(error) if error.code == ErrorCode::Stale => (),
                result => {
                    result?;
                }
            }
        }
        Ok(())
    }

    /// Complete a sealed legacy Smoke round with the deterministic reducer.
    /// A caller may retry after an interrupted CAS publication or lost ACK.
    pub async fn aggregate_compute(&self, id: ExperimentId) -> Result<Value> {
        let start = self.now();
        let selected = self
            .write({
                let id = id.clone();
                move |db| read_round(db, id.as_str())
            })
            .await?;
        let Some(selected) = selected else {
            return self.experiment_status(id).await;
        };
        let cas = self.cas.clone();
        let index = selected.index;
        let generation = selected.generation;
        let parent = selected.parent.sha256;
        let (computed, output) = tokio::task::spawn_blocking(move || {
            let mut output = Vec::new();
            let updates = selected
                .inputs
                .into_iter()
                .map(|(entry, artifact)| {
                    Ok(Update {
                        id: entry.task_id,
                        device: entry.device_id,
                        tokens: entry.weight,
                        file: source(&cas, artifact)?,
                        mask: None,
                    })
                })
                .collect::<Result<_>>()?;
            let result = aggregation::compute(
                source(&cas, selected.parent)?,
                updates,
                &mut output,
                &ComputeRound {
                    profile: ComputeProfile::Smoke,
                    frozen: selected.frozen,
                    round: index + 1,
                    order: UpdateOrder::Sorted,
                },
            )?;
            let size = output.len() as u64;
            let checked = verify_file(
                &mut Cursor::new(&output),
                size,
                Layout::Legacy,
                Some(&tensor_specs(true)),
            )?;
            if checked.frozen != selected.frozen {
                return Err(err(
                    ErrorCode::FrozenAChanged,
                    "reducer changed frozen tensors",
                ));
            }
            Ok::<_, KvalahError>((
                (
                    Artifact {
                        sha256: checked.sha256,
                        bytes: size,
                    },
                    result,
                    selected.accepted,
                ),
                output,
            ))
        })
        .await
        .map_err(|_| {
            err(
                ErrorCode::Unavailable,
                "legacy reducer process did not complete",
            )
        })??;
        let (output_artifact, result, accepted) = computed;
        self.store
            .publish_coordinator(
                output_artifact,
                "checkpoint".into(),
                start,
                Cursor::new(output),
            )?
            .resolve()
            .await?;
        let at = self.now();
        self.write(move |db| {
            let id=id.as_str();
            let (current_index,state):(u64,String)=db.query_row("SELECT current_round,state FROM experiments WHERE id=?",
                [id],|r|Ok((r.get(0)?,r.get(1)?))).map_err(sql_error)?;
            let (round,stored,accepted_now):(String,String,Option<String>)=db.query_row(
                "SELECT state,COALESCE(checkpoint_hash,parent_hash),accepted FROM rounds WHERE (experiment_id,idx,attempt)=(?,?,?)",
                params![id,index,generation],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(sql_error)?;
            let hash=output_artifact.sha256.to_string();
            if round=="COMMITTED" {
                if stored!=hash {return Err(err(ErrorCode::DuplicateDifferent,"another checkpoint already committed"));}
                return experiment_status(db,id);
            }
            let plan=get_plan(db,id,index,generation)?;
            if current_index!=index||attempt(db,id,index)?!=generation||!matches!(state.as_str(),"RUNNING"|"PAUSED")
                ||round!="AGGREGATING"||stored!=parent.to_string()||accepted_now.as_deref()!=Some(&accepted)||cursor(db,id)?!=plan.contract.cursor {
                return Err(err(ErrorCode::Stale,"round changed during legacy reduction"));
            }
            let finish:bool=db.query_row("SELECT finish_after_round FROM kvalah_coordinator_cursor_v1 WHERE experiment_id=?",
                [id],|r|r.get(0)).map_err(sql_error)?;
            let next=plan.contract.next_cursor;
            let lineage=record(&json!({"parent":parent,"round":index,"attempt":generation,
                "order":result.order,"weights":result.weights,"total_tokens":result.total}))?;
            db.execute("INSERT INTO checkpoints(hash,experiment_id,round_idx,created_at,lineage) VALUES (?,?,?,?,?)",
                params![hash,id,index+1,at,lineage]).map_err(sql_error)?;
            db.execute("UPDATE kvalah_coordinator_cursor_v1 SET cursor_epoch=?,cursor_index=? WHERE experiment_id=?",
                params![next.epoch.get(),next.index.get(),id]).map_err(sql_error)?;
            db.execute("UPDATE rounds SET state='COMMITTED',committed_at=?,checkpoint_hash=?,aggregation_ms=? WHERE (experiment_id,idx,attempt)=(?,?,?)",
                params![at,hash,at.saturating_sub(start),id,index,generation]).map_err(sql_error)?;
            let done=finish||index+1>=bounds(&plan.config,"rounds",1,3)?;
            let final_eval=done&&plan.config["desktop_smoke_request"].is_string();
            db.execute("UPDATE experiments SET state=?,finished_at=? WHERE id=?",
                params![if final_eval {"EVALUATING"} else if done {"COMPLETED"} else {"PAUSED"},(done&&!final_eval).then_some(at),id]).map_err(sql_error)?;
            event(db,at,("info","round.committed"),(Some(id),None,None),&json!({"round":index,"checkpoint":hash,"tokens":result.total}))?;
            experiment_status(db,id)
        }).await
    }
}
