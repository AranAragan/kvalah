use super::*;
use kvalah_core::TrainCursor;
use kvalah_fusion::{
    evaluation::{Split, ValidationReference, ValidationScore, quality_gate},
    round::QualityRule,
};

impl Coordinator {
    pub async fn finish_fusion_training(&self, id: String, evaluation: String) -> Result<Value> {
        let finished = self
            .record_fusion_validation(id.clone(), evaluation)
            .await?;
        if finished["status"] == "VALIDATED"
            && let Some(next) = self.continue_training_if_ready(&id).await?
        {
            return Ok(next);
        }
        Ok(finished)
    }

    pub(crate) async fn record_fusion_validation(
        &self,
        id: String,
        evaluation: String,
    ) -> Result<Value> {
        let authority = self.identity.clone();
        let lookup = evaluation.clone();
        self.apply_fusion_validation(id, evaluation, move |tx| {
            crate::evaluation::verified_validation(tx, &lookup, &authority)
        })
        .await
    }

    // Callers supply either a verified signed remote receipt or measurements
    // from the local, pinned CPU Sidecar. Both go through the same transaction.
    pub(super) async fn apply_fusion_validation(
        &self,
        id: String,
        evaluation: String,
        load: impl FnOnce(&Connection) -> Result<(Value, Value)> + Send + 'static,
    ) -> Result<Value> {
        let clock = self.clock.clone();
        self.training_write(move|tx,_|{
            let at=clock();
            let mut round=active_run(tx,&id)?;
            if round.config["lastEvaluated"]["evaluation_id"]==evaluation{
                return Ok(json!({"id":id,"status":round.status,"assessment":round.config["lastEvaluated"]}));
            }
            if round.status!="EVALUATING"{return Err(err(ErrorCode::Stale,"Fusion candidate is not awaiting Validation"));}
            let (assignment,result)=load(tx)?;
            let pin=&round.config["evaluation"];
            let validation=&round.config["validationContract"];
            let digest:Sha256Digest=safe(&pin["checkpoint"])?;
            if assignment["evaluation_mode"]!="paired"||assignment["checkpoint_sha256"]!=json!(digest)
                ||assignment["expert_id"]!=round.expert||assignment["expert_version"]!=pin["version"]
                ||assignment["dataset_manifest_sha256"]!=json!(round.spec.dataset_sha256)
                ||assignment["rows_sha256"]!=validation["rows_sha256"]||assignment["context"]!=validation["max_length"]
                ||assignment["model_sha256"]!=validation["control_model_sha256"]||assignment["adapter_schema"]["sha256"]!=json!(round.spec.schema_sha256){
                return Err(err(ErrorCode::ForbiddenScope,"Validation assignment differs from the pinned Fusion evidence"));
            }
            let tokens=validation["supervised_tokens"].as_u64().ok_or_else(||err(ErrorCode::TokenMismatch,"Validation count was not pinned"))?;
            let score=|i:usize|->Result<ValidationScore>{
                let pass=&result["passes"][i];
                Ok(ValidationScore{split:Split::Validation,tokens:safe(&pass["supervised_tokens"])?,
                    nll_sum:safe(&pass["sum_nll"])?})
            };
            let prev=tx.query_row("SELECT metrics,passed FROM expert_validation WHERE expert=? AND version=?",
                params![round.expert,round.config["parentVersion"].as_u64()],|r|Ok((r.get::<_,String>(0)?,r.get::<_,bool>(1)?)))
                .optional().map_err(sql_error)?;
            let mut reference=Vec::new();
            if let Some((serialized,passed))=prev{
                let mut m:Value=decode(&serialized)?;
                m["passed"]=json!(passed);
                reference.push(safe::<ValidationReference>(&m)?);
            }
            if !round.config["bestValidated"].is_null(){
                reference.push(safe::<ValidationReference>(&round.config["bestValidated"])?);
            }
            let rule:QualityRule=safe(&round.config["contract"]["acceptance"])?;
            let validation_hash:Sha256Digest=safe(&validation["rows_sha256"])?;
            let assessment=quality_gate(&rule,validation_hash,round.spec.dataset_sha256,tokens,&score(1)?,&score(0)?,&reference)?;
            let passed=assessment.passed();
            let version=safe::<u64>(&pin["version"])?;
            let expert_status=if passed{"VALIDATED"}else{"REJECTED"};
            let run_status=if passed{"VALIDATED"}else{"REJECTED_QUALITY"};
            let approved:TrainCursor=safe(&round.config["acceptedPosition"])?;
            let next:TrainCursor=safe(&round.config["next"])?;
            if (next.epoch,next.index)<(approved.epoch,approved.index){
                return Err(err(ErrorCode::Stale,"accepted Train cursor cannot move backward"));
            }
            if tx.execute("UPDATE experts SET status=? WHERE id=? AND version=? AND status='EVALUATING' AND EXISTS(
                SELECT 1 FROM checkpoints WHERE expert=? AND version=? AND hash=?)",
                params![expert_status,round.expert,version,round.expert,version,digest.to_string()]).map_err(sql_error)?!=1{
                return Err(err(ErrorCode::Stale,"expert head changed while validating"));
            }
            let mut documented=value(&assessment)?;
            documented.as_object_mut().expect("quality record").remove("passed");
            tx.execute("INSERT INTO expert_validation VALUES (?,?,?,?)",params![round.expert,version,record(&documented)?,passed]).map_err(sql_error)?;
            if passed{
                tx.execute("INSERT INTO fusion_accepted_progress_v1 VALUES (?,?,?,?)",
                    params![round.expert,version,next.epoch.get(),next.index.get()]).map_err(sql_error)?;
                round.config["acceptedPosition"]=json!(next);
                round.config["acceptedRounds"]=json!(round.config["acceptedRounds"].as_u64().unwrap_or(0)+1);
                round.config["lastAccepted"]=json!({"version":version,"sha256":digest});
            }
            documented["passed"]=json!(passed);
            documented["version"]=json!(version);
            documented["sha256"]=json!(digest);
            documented["evaluation_id"]=json!(evaluation);
            if let Some(proof)=result.get("local_cpu_attestation"){
                documented["local_cpu_attestation"]=proof.clone();
            }
            documented["supervised_tokens"]=json!(tokens);
            round.config["lastEvaluated"]=documented;
            if passed&&round.config["bestValidated"]["candidate_nll"].as_f64().is_none_or(|n|
                round.config["lastEvaluated"]["candidate_nll"].as_f64().is_some_and(|c|c<n)) {
                round.config["bestValidated"]=round.config["lastEvaluated"].clone();
            }
            if passed && super::provision::can_continue(&round.config) {
                round.config["nextRoundDue"] = json!(at);
            }
            tx.execute("INSERT INTO expert_events(expert,status,created) VALUES (?,?,?)",params![round.expert,expert_status,at]).map_err(sql_error)?;
            tx.execute("UPDATE runs SET status=?,config=?,failure=NULL WHERE id=?",params![run_status,record(&round.config)?,id]).map_err(sql_error)?;
            Ok(json!({"id":id,"status":run_status,"assessment":round.config["lastEvaluated"],"accepted_position":round.config["acceptedPosition"]}))
        }).await
    }

    pub async fn training_round_evidence(&self, id: String) -> Result<Value> {
        self.training_ready()?;
        let public = self.identity.public.clone();
        self.store.read(Store::Fusion,move|tx|{
            let r=active_run(tx,&id)?;
            let mut st=tx.prepare("SELECT l.id,l.state,l.manifest,l.result,e.envelope,e.sha256,e.public_key FROM leases l LEFT JOIN fusion_training_receipts_v1 e
                ON e.assignment=l.id WHERE l.run=? ORDER BY l.round,l.slot,l.rowid").map_err(sql_error)?;
            let read=st.query_map([&id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,
                r.get::<_,Option<String>>(3)?,r.get::<_,Option<String>>(4)?,r.get::<_,Option<String>>(5)?,r.get::<_,Option<String>>(6)?))).map_err(sql_error)?;
            let mut attempts=Vec::new();
            for row in read{
                let (assignment,state,envelope,result,receipt,digest,worker_key)=row.map_err(sql_error)?;
                let mut step_query=tx.prepare("SELECT record FROM fusion_step_telemetry_v1 WHERE assignment=? ORDER BY step").map_err(sql_error)?;
                let steps=step_query.query_map([&assignment],|r|r.get::<_,String>(0)).map_err(sql_error)?
                    .map(|v|decode::<Value>(&v.map_err(sql_error)?)).collect::<Result<Vec<_>>>()?;
                attempts.push(json!({"id":assignment,"state":state,"assignment":decode::<Value>(&envelope)?,
                    "result":result.map(|s|decode::<Value>(&s)).transpose()?,"receipt_sha256":digest,
                    "receipt":receipt.map(|s|decode::<Value>(&s)).transpose()?,"worker_signing_key":worker_key,"steps":steps}));
            }
            Ok(json!({"id":id,"status":r.status,"config":r.config,"coordinator_signing_key":public,"assignments":attempts}))
        })?.resolve().await
    }
}
