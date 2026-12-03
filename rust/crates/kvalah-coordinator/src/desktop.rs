//! Bounded local administrative views used by the native laboratory Desktop.
use crate::{Coordinator, ErrorCode, Result, Store, decode, err, evaluation, sql_error};
use evaluation::{control::Control, exists};
use kvalah_core::{Sha256Digest, Timestamp};
use kvalah_fusion::{
    composition::{Composition, CompositionRegistry, Recipe},
    registry::Registry,
};
use kvalah_security::PublicIdentity;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;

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
                "SELECT id,alias,state,last_heartbeat,accepted_count,runtime_version FROM devices ORDER BY created_at DESC,id LIMIT 256",
                [],
                |r| {
                    let heartbeat = r.get::<_, Option<u64>>(3)?;
                    let age = heartbeat.and_then(|stamp| now.checked_sub(stamp));
                    Ok(json!({
                        "id":r.get::<_,String>(0)?,"alias":r.get::<_,String>(1)?,
                        "state":r.get::<_,String>(2)?,"last_heartbeat":heartbeat,
                        "accepted_count":r.get::<_,u64>(4)?,"runtime_version":r.get::<_,Option<String>>(5)?,
                        "online":age.is_some_and(|ms|ms<=30_000),"heartbeat_age_ms":age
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
