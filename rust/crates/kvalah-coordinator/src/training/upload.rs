use super::*;
use kvalah_fusion::{
    aggregation::{self, FusionRound, Source},
    experts,
    registry::WeightStorage,
};
use kvalah_protocol::tensors::{Layout, verify_file};
use kvalah_storage::Artifact;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};

const MAX_QUOTA: u64 = 8 << 30;
const MAX_BUFFER: u64 = 64 << 20;

fn spool() -> Result<File> {
    tempfile::tempfile().map_err(|_| {
        err(
            ErrorCode::DiskSpace,
            "Fusion could not allocate a temporary checkpoint",
        )
    })
}

fn io_failure(_: io::Error) -> KvalahError {
    err(
        ErrorCode::Unavailable,
        "Fusion checkpoint stream could not be read or written",
    )
}

fn layout(tx: &Connection, id: &str, at: u64) -> Result<StreamLayout> {
    let raw = tx
        .query_row(
            "SELECT layout FROM kvalah_rust_fusion_uploads_v1 WHERE id=? AND expires>?",
            params![id, at],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or_else(|| err(ErrorCode::NotFound, "begin the Fusion upload first"))?;
    let layout: StreamLayout = decode(&raw)?;
    layout.validate()?;
    Ok(layout)
}

fn progress(tx: &Connection, l: &TrainingLease, layout: &StreamLayout) -> Result<Value> {
    let mut stmt = tx
        .prepare("SELECT idx,hash FROM kvalah_rust_fusion_upload_parts_v1 WHERE id=? ORDER BY idx")
        .map_err(sql_error)?;
    let existing = stmt
        .query_map([&l.id], |r| {
            Ok((r.get::<_, usize>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(sql_error)?;
    let mut pending = vec![true; layout.parts.len()];
    for row in existing {
        let (idx, hash) = row.map_err(sql_error)?;
        let part = layout.parts.get(idx).ok_or_else(|| {
            err(
                ErrorCode::HashMismatch,
                "staged Fusion part index is invalid",
            )
        })?;
        if part.sha256.to_string() != hash {
            return Err(err(
                ErrorCode::HashMismatch,
                "staged Fusion part identity changed",
            ));
        }
        pending[idx] = false;
    }
    let missing = pending
        .into_iter()
        .enumerate()
        .filter_map(|(i, missing)| missing.then_some(i))
        .collect::<Vec<_>>();
    Ok(json!({"upload_id":l.id,"missing":missing,"receipt":l.result}))
}

fn result_limit(l: &TrainingLease) -> u64 {
    l.manifest["result_bytes"]
        .as_u64()
        .unwrap_or(l.round.spec.bytes)
        + MIB
}

fn record_layout(tx: &Connection, file: bool, layout: &StreamLayout) -> Result<()> {
    if file {
        tx.execute(
            "INSERT OR IGNORE INTO weight_files VALUES (?,?,?)",
            params![layout.sha256.to_string(), layout.bytes, record(layout)?],
        )
        .map_err(sql_error)?;
    }
    Ok(())
}

fn read_source(file: File, artifact: Artifact) -> Source<File> {
    Source {
        reader: file,
        bytes: artifact.bytes,
        sha256: artifact.sha256,
    }
}

fn read_buffer(file: File, bytes: u64) -> Result<Vec<u8>> {
    if bytes > MAX_BUFFER {
        return Err(err(
            ErrorCode::TooLarge,
            "buffer checkpoint exceeds its profile",
        ));
    }
    let mut output = Vec::new();
    file.take(bytes + 1)
        .read_to_end(&mut output)
        .map_err(io_failure)?;
    if output.len() as u64 != bytes {
        return Err(err(
            ErrorCode::HashMismatch,
            "buffer checkpoint length changed",
        ));
    }
    Ok(output)
}

fn combined_parts(
    store: &Storage,
    cas: &ReadCas,
    lease: &str,
    layout: &StreamLayout,
) -> Result<File> {
    let mut input = spool()?;
    for (index, &part) in layout.parts.iter().enumerate() {
        let id = lease.to_owned();
        // Yield the storage writer between chunks so heartbeats and renewals can proceed.
        let entry = store.read(Store::Fusion, move |db| {
            db.query_row("SELECT p.hash,b.payload FROM kvalah_rust_fusion_upload_parts_v1 p
                LEFT JOIN kvalah_rust_fusion_staged_bytes_v1 b USING(id,idx) WHERE p.id=? AND p.idx=?",
                params![id,index], |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<Vec<u8>>>(1)?)))
                .optional().map_err(sql_error)
        })?.wait()?;
        let (stored, bytes) =
            entry.ok_or_else(|| err(ErrorCode::Stale, "Fusion upload was retired"))?;
        if stored != part.sha256.to_string() {
            return Err(err(ErrorCode::HashMismatch, "staged Fusion part changed"));
        }
        match bytes {
            Some(data) if data.len() as u64 == part.bytes && sha256(&data) == part.sha256 => {
                input.write_all(&data).map_err(io_failure)?
            }
            Some(_) => return Err(err(ErrorCode::HashMismatch, "staged Fusion bytes differ")),
            // Uploads started on the previous laboratory build used its immutable CAS.
            None => cas.download(part, &mut input)?,
        }
    }
    if input.metadata().map_err(io_failure)?.len() != layout.bytes {
        return Err(err(ErrorCode::HashMismatch, "staged update length differs"));
    }
    input.seek(SeekFrom::Start(0)).map_err(io_failure)?;
    let digest = kvalah_protocol::hash::sha256_reader(&mut input).map_err(io_failure)?;
    if digest != layout.sha256 {
        return Err(err(
            ErrorCode::HashMismatch,
            "entire staged update differs from its declared SHA-256",
        ));
    }
    input.seek(SeekFrom::Start(0)).map_err(io_failure)?;
    Ok(input)
}

struct Candidate {
    id: String,
    device: DeviceId,
    tokens: u64,
    artifact: Artifact,
    mask: Option<Vec<String>>,
}

fn round_identity(r: &Round, frozen: Sha256Digest) -> Result<(experts::Expert, experts::Round)> {
    let digest: Sha256Digest = safe(&r.config["parent"])?;
    let e = experts::Expert {
        id: r.expert.clone(),
        schema_sha256: r.spec.schema_sha256,
        tensors: r.spec.tensors.clone(),
        checkpoint: experts::Checkpoint {
            hash: digest,
            frozen,
        },
    };
    let round = experts::Round {
        id: r.config["contract"]["id"]
            .as_str()
            .ok_or_else(|| err(ErrorCode::InvalidSchema, "round identity missing"))?
            .into(),
        expert: e.id.clone(),
        parent: digest,
        schema: e.schema_sha256,
        frozen,
        algorithm: experts::Algorithm::FedAvg,
        config: json!({}),
        min_devices: None,
    };
    Ok((e, round))
}

fn reduce(
    r: &Round,
    base: Source<File>,
    files: Vec<(Candidate, File)>,
    mut output: impl Write,
    required: bool,
) -> Result<Value> {
    let file = r.spec.storage == WeightStorage::File || files.iter().any(|(c, _)| c.mask.is_some());
    let mut base = base;
    let frozen = verify_file(
        &mut base.reader,
        base.bytes,
        if file { Layout::Fusion } else { Layout::Legacy },
        Some(&r.spec.tensors),
    )?;
    if frozen.sha256 != base.sha256 {
        return Err(err(
            ErrorCode::HashMismatch,
            "training parent identity differs",
        ));
    }
    base.reader.seek(SeekFrom::Start(0)).map_err(io_failure)?;
    if file {
        let min = files.len();
        let active = r
            .spec
            .tensors
            .iter()
            .filter(|t| t.trainable)
            .map(|t| t.name.clone())
            .collect::<Vec<_>>();
        let outcomes = files
            .into_iter()
            .map(|(c, file)| aggregation::Update {
                id: c.id,
                device: c.device.to_string(),
                tokens: c.tokens,
                file: read_source(file, c.artifact),
                mask: c.mask,
            })
            .collect::<Vec<_>>();
        let measured = aggregation::file_backed(
            base,
            outcomes,
            &mut output,
            &FusionRound {
                schema: &r.spec.tensors,
                frozen: frozen.frozen,
                min_devices: min,
                max_delta_norm: 1024.0,
                required_coverage: (required && r.config["plan"]["partition"] == "layers")
                    .then_some(active.as_slice()),
            },
        )?;
        return Ok(
            json!({"total_tokens":measured.total,"updates":measured.order,
            "algorithm":if r.config["plan"]["partition"]=="layers"{"masked-fedavg"}else{"fedavg"}}),
        );
    }
    let (expert, round) = round_identity(r, frozen.frozen)?;
    let base = read_buffer(base.reader, base.bytes)?;
    let config = sha256(&canonical(&json!({"algorithm":"fedavg","config":{}}))?);
    let group = r.config["group"].as_str().unwrap_or("lan");
    let mut assignments = Vec::new();
    let mut updates = Vec::new();
    for (meta, file) in files {
        assignments.push(experts::Assignment {
            id: meta.id.clone(),
            device: meta.device.to_string(),
            tokens: meta.tokens,
            group: group.into(),
        });
        let identity = experts::UpdateIdentity {
            id: meta.id,
            device: meta.device.to_string(),
            round: round.id.clone(),
            expert: expert.id.clone(),
            parent: round.parent,
            schema: round.schema,
            frozen: round.frozen,
            config,
            tokens: meta.tokens,
            payload_sha256: meta.artifact.sha256,
        };
        updates.push((identity, read_buffer(file, meta.artifact.bytes)?));
    }
    let vector = updates
        .iter()
        .map(|(identity, payload)| experts::Update { identity, payload })
        .collect();
    let out = experts::aggregate(
        experts::Request {
            expert: &expert,
            round: &round,
            base: &base,
            assignments: &assignments,
            previous: None,
            max_norm: 1024.0,
        },
        vector,
    )?;
    output.write_all(&out.payload).map_err(io_failure)?;
    value(&out.metrics)
}

impl Coordinator {
    pub(crate) async fn fusion_upload_begin(
        &self,
        device: DeviceId,
        id: String,
        input: Value,
    ) -> Result<Value> {
        let authority = self.identity.clone();
        let clock = self.clock.clone();
        self.training_write(move|tx,coord|{
            let at=clock();
            let d=Device::get(coord,&device,false)?;
            let l=lease(tx,&id,&device,&authority)?;
            authorized(tx,&l,&d,at,true)?;
            let view:StreamLayout=safe(&input["artifact"])?;
            view.validate()?;
            if input["tokens"]!=l.manifest["expected_tokens"]{return Err(err(ErrorCode::TokenMismatch,"update tokens differ from the assigned shard"));}
            if view.bytes>result_limit(&l){return Err(err(ErrorCode::TooLarge,"update exceeds declared expert result size"));}
            if let Some(result)=&l.result{
                if result["sha256"]!=json!(view.sha256){return Err(err(ErrorCode::DuplicateDifferent,"upload differs from accepted update"));}
                return Ok(json!({"upload_id":id,"missing":[],"receipt":result}));
            }
            tx.execute("DELETE FROM kvalah_rust_fusion_uploads_v1 WHERE expires<=?",[at]).map_err(sql_error)?;
            let until=l.round.expires.min(l.expiry.saturating_add(DELIVERY_MS));
            let old=tx.query_row("SELECT layout FROM kvalah_rust_fusion_uploads_v1 WHERE id=?",[&id],|r|r.get::<_,String>(0)).optional().map_err(sql_error)?;
            if let Some(raw)=old{
                if canonical(&decode::<Value>(&raw)?)?!=canonical(&view)?{
                    return Err(err(ErrorCode::DuplicateDifferent,"resumed Fusion upload changed its descriptor"));
                }
                tx.execute("UPDATE kvalah_rust_fusion_uploads_v1 SET expires=max(expires,?) WHERE id=?",params![until,id]).map_err(sql_error)?;
            }else{
                let (reserved,count,mine):(u64,u64,u64)=tx.query_row("SELECT coalesce(sum(u.bytes),0),count(*),
                    count(CASE WHEN l.device=? THEN 1 END) FROM kvalah_rust_fusion_uploads_v1 u JOIN leases l USING(id)",
                    [device.as_str()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(sql_error)?;
                if mine>0{return Err(err(ErrorCode::RateLimited,"Worker already has an open Fusion upload"));}
                if reserved.saturating_add(view.bytes)>MAX_QUOTA||count>=8{return Err(err(ErrorCode::DiskSpace,"Fusion upload quota exceeded"));}
                tx.execute("INSERT INTO kvalah_rust_fusion_uploads_v1 VALUES (?,?,?,?)",params![id,record(&view)?,view.bytes,until]).map_err(sql_error)?;
            }
            progress(tx,&l,&view)
        }).await
    }

    pub(crate) async fn fusion_upload_part(
        &self,
        device: DeviceId,
        id: String,
        index: usize,
        hash: Sha256Digest,
        bytes: Vec<u8>,
        request_id: Option<&str>,
    ) -> Result<Value> {
        let profile = std::env::var_os("KVALAH_LAB_PROFILE_PHASES").is_some();
        let started = std::time::Instant::now();
        let offered_bytes = bytes.len();
        let clock = self.clock.clone();
        let authority = self.identity.clone();
        let prechecked = (
            device.clone(),
            id.clone(),
            authority.clone(),
            clock.clone(),
            bytes.len() as u64,
        );
        let expected = self
            .training_write(move |tx, coord| {
                let (device, id, authority, clock, count) = prechecked;
                let at = clock();
                let d = Device::get(coord, &device, false)?;
                let l = lease(tx, &id, &device, &authority)?;
                authorized(tx, &l, &d, at, true)?;
                if l.result.is_some() {
                    return Ok(None);
                }
                let layout = layout(tx, &id, at)?;
                let part = layout
                    .parts
                    .get(index)
                    .filter(|p| p.sha256 == hash && p.bytes == count)
                    .ok_or_else(|| {
                        err(
                            ErrorCode::ChunkRetry,
                            "Fusion part is outside the declared update",
                        )
                    })?;
                Ok(Some((*part, layout.sha256)))
            })
            .await?;
        if let Some((part, _)) = expected
            && sha256(&bytes) != part.sha256
        {
            return Err(err(
                ErrorCode::ChunkRetry,
                "part hash differs from declared bytes",
            ));
        }
        let (status, wrote) = self
            .training_write(move |tx, coord| {
                let at = clock();
                let d = Device::get(coord, &device, false)?;
                let l = lease(tx, &id, &device, &authority)?;
                authorized(tx, &l, &d, at, true)?;
                if let Some(receipt) = l.result {
                    return Ok((receipt, false));
                }
                let layout = layout(tx, &id, at)?;
                if expected.map(|p| p.1) != Some(layout.sha256) {
                    return Err(err(ErrorCode::Stale, "Fusion upload declaration changed"));
                }
                tx.execute(
                    "INSERT OR IGNORE INTO kvalah_rust_fusion_upload_parts_v1 VALUES (?,?,?)",
                    params![id, index, hash.to_string()],
                )
                .map_err(sql_error)?;
                let written = tx
                    .execute(
                        "INSERT OR IGNORE INTO kvalah_rust_fusion_staged_bytes_v1 VALUES (?,?,?)",
                        params![id, index, bytes],
                    )
                    .map_err(sql_error)?;
                Ok((progress(tx, &l, &layout)?, written != 0))
            })
            .await?;
        if profile {
            eprintln!(
                "{}",
                json!({"event":"upload_durable","id":request_id,"index":index,
                "verified_bytes":offered_bytes,"new_durable_bytes":if wrote {offered_bytes} else {0},
                "replayed":!wrote,"local_ms":started.elapsed().as_secs_f64()*1000.})
            );
        }
        Ok(status)
    }

    pub(crate) async fn fusion_upload_complete(
        &self,
        device: DeviceId,
        id: String,
        body: Value,
        original: bytes::Bytes,
    ) -> Result<Value> {
        let authority = self.identity.clone();
        let clock = self.clock.clone();
        let context = (device.clone(), id.clone(), authority.clone(), clock.clone());
        let initial = self
            .training_write(move |tx, coord| {
                let (device, id, authority, clock) = context;
                let at = clock();
                let d = Device::get(coord, &device, false)?;
                let l = lease(tx, &id, &device, &authority)?;
                authorized(tx, &l, &d, at, true)?;
                #[derive(serde::Deserialize)]
                struct Submitted<'a> {
                    #[serde(borrow)]
                    receipt: &'a serde_json::value::RawValue,
                }
                let submitted: Submitted<'_> = serde_json::from_slice(&original).map_err(|_| {
                    err(
                        ErrorCode::InvalidSchema,
                        "missing original training receipt",
                    )
                })?;
                let receipt = submitted.receipt.get().as_bytes();
                let tokens: u64 = safe(&l.manifest["expected_tokens"])?;
                let key = PublicIdentity::from_spki_b64(&d.key)?;
                if let Some(saved) = &l.result {
                    let digest: Sha256Digest = safe(&saved["sha256"])?;
                    let submitted = training_evidence::verify_wire_receipt(
                        &l.manifest,
                        receipt,
                        &key,
                        digest,
                        tokens,
                    )?;
                    if saved["receipt_sha256"] != json!(submitted.digest()) {
                        return Err(err(
                            ErrorCode::DuplicateDifferent,
                            "accepted training receipt differs",
                        ));
                    }
                    return Ok((l, None));
                }
                let view = layout(tx, &id, at)?;
                let verified = training_evidence::verify_wire_receipt(
                    &l.manifest,
                    receipt,
                    &key,
                    view.sha256,
                    tokens,
                )?;
                if progress(tx, &l, &view)?["missing"]
                    .as_array()
                    .is_some_and(|v| !v.is_empty())
                {
                    return Err(err(ErrorCode::Conflict, "Fusion upload is incomplete"));
                }
                Ok((l, Some((view, verified, d.key))))
            })
            .await?;
        let (l, Some((view, verified, verified_key))) = initial else {
            self.aggregate_training(&initial.0.round.id).await?;
            return self.fusion_training_status(device, id).await;
        };
        let file = l.round.spec.storage == WeightStorage::File;
        let buffer = self.store.fusion_cas()?.resolve().await?;
        let weights = if file {
            Some(self.store.fusion_weights()?.resolve().await?)
        } else {
            None
        };
        let blob = Artifact {
            sha256: view.sha256,
            bytes: view.bytes,
        };
        let tokens = l.manifest["expected_tokens"].as_u64().ok_or_else(|| {
            err(
                ErrorCode::TokenMismatch,
                "assignment has no exact token count",
            )
        })?;
        let pin = safe::<Sha256Digest>(&l.round.config["contract"]["sha256"])?;
        let candidate = Candidate {
            id: l.id.clone(),
            device: l.device.clone(),
            tokens,
            artifact: blob,
            mask: safe(&l.manifest["parameter_mask"])?,
        };
        let parent = Artifact {
            sha256: safe(&l.manifest["parent"])?,
            bytes: safe(&l.round.config["weight"]["bytes"])?,
        };
        let round = l.round;
        let layout_for_check = view.clone();
        let store = self.store.clone();
        let upload_id = id.clone();
        let input = tokio::task::spawn_blocking(move || {
            let mut update = combined_parts(&store, &buffer, &upload_id, &layout_for_check)?;
            let base = weights.as_ref().unwrap_or(&buffer).open_verified(parent)?;
            reduce(
                &round,
                read_source(base, parent),
                vec![(candidate, update.try_clone().map_err(io_failure)?)],
                io::sink(),
                false,
            )?;
            update.seek(SeekFrom::Start(0)).map_err(io_failure)?;
            Ok::<_, KvalahError>(update)
        })
        .await
        .map_err(|_| err(ErrorCode::Unavailable, "Fusion update validation stopped"))?;
        let input = match input {
            Ok(file) => file,
            Err(e) if e.code == ErrorCode::Stale => {
                // A concurrent identical completion may already have retired this staging area.
                let status = self
                    .fusion_training_status(device.clone(), id.clone())
                    .await?;
                if let Some(digest) = status.get("receipt_sha256") {
                    if *digest == json!(verified.digest()) {
                        return Ok(status);
                    }
                    return Err(err(
                        ErrorCode::DuplicateDifferent,
                        "accepted training receipt differs",
                    ));
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        if file {
            self.store.publish_fusion_weight(blob, input)?
        } else {
            self.store.publish_fusion(blob, input)?
        }
        .resolve()
        .await?;
        let again = (device.clone(), id.clone());
        let run=self.training_write(move|tx,coord|{
            let (device,id)=again;
            let at=clock();
            let d=Device::get(coord,&device,false)?;
            let l=lease(tx,&id,&device,&authority)?;
            authorized(tx,&l,&d,at,true)?;
            if d.key!=verified_key{return Err(err(ErrorCode::BadSignature,"Worker signing key changed during upload"));}
            if let Some(result)=l.result{
                if result["sha256"]!=json!(blob.sha256)||result["receipt_sha256"]!=json!(verified.digest()){
                    return Err(err(ErrorCode::DuplicateDifferent,"accepted training receipt differs"));
                }
                return Ok(l.round.id);
            }
            if l.manifest["round_contract_sha256"]!=json!(pin)||layout(tx,&id,at)?.sha256!=blob.sha256{
                return Err(err(ErrorCode::Stale,"Fusion update belongs to a retired round"));
            }
            let head=tx.query_row("SELECT version FROM experts WHERE id=? AND status='TRAINING'",[&l.round.expert],
                |r|r.get::<_,u64>(0)).map_err(sql_error)?;
            if l.round.config["registryHead"]!=head{return Err(err(ErrorCode::Stale,"expert changed during training"));}
            let steps:u64=tx.query_row("SELECT count(*) FROM fusion_step_telemetry_v1 WHERE assignment=?",[&id],|r|r.get(0)).map_err(sql_error)?;
            let telemetry=measured(&body["telemetry"],tokens);
            let result=json!({"status":"accepted","id":id,"device":device,"sha256":blob.sha256,"bytes":blob.bytes,
                "tokens":tokens,"expert":l.round.expert,"round":l.manifest["round"],"parent":l.manifest["parent"],"schema":l.manifest["schema"],
                "parameter_mask":l.manifest["parameter_mask"],"train_sha256":l.manifest["artifacts"][1]["sha256"],
                "training":l.manifest["training"],"backend":l.manifest["backend"],"model_sha256":l.manifest["model_sha256"],
                "receipt_sha256":verified.digest(),"receipt_evidence":"worker_ed25519","step_telemetry":{"count":steps,
                    "status":if l.manifest["training"]["local_steps"]==steps{"COMPLETE"}else{"INCOMPLETE"}},"telemetry":telemetry});
            record_layout(tx,file,&view)?;
            verified.persist(tx,&d.key)?;
            tx.execute("UPDATE leases SET state='accepted',result=? WHERE id=?",params![record(&result)?,id]).map_err(sql_error)?;
            tx.execute("DELETE FROM kvalah_rust_fusion_uploads_v1 WHERE id=?",[&id]).map_err(sql_error)?;
            let accepted=tx.query_row("SELECT count(DISTINCT device),count(DISTINCT slot),coalesce(sum(json_extract(result,'$.tokens')),0)
                FROM leases WHERE run=? AND round=? AND state='accepted'",params![l.round.id,l.manifest["round"].as_u64()],
                |r|Ok((r.get::<_,u64>(0)?,r.get::<_,u64>(1)?,r.get::<_,u64>(2)?))).map_err(sql_error)?;
            if l.round.config["quorum"]==accepted.0{
                if accepted.0!=accepted.1||l.round.config["tokens"]!=accepted.2{
                    return Err(err(ErrorCode::TokenMismatch,"Fusion quorum differs from the confirmed slot coverage"));
                }
                tx.execute("UPDATE runs SET status='AGGREGATING' WHERE id=?",[&l.round.id]).map_err(sql_error)?;
                tx.execute("UPDATE experts SET status='AGGREGATING' WHERE id=?",[&l.round.expert]).map_err(sql_error)?;
                tx.execute("INSERT INTO expert_events(expert,status,created) VALUES (?,'AGGREGATING',?)",params![l.round.expert,at]).map_err(sql_error)?;
            }
            Ok(l.round.id)
        }).await?;
        self.aggregate_training(&run).await?;
        self.fusion_training_status(device, id).await
    }

    pub(super) async fn resume_training_aggregation(&self) -> Result<()> {
        let next = self
            .store
            .read(Store::Fusion, |tx| {
                tx.query_row(
                    "SELECT r.id FROM runs r JOIN kvalah_rust_fusion_runs_v1 f USING(id)
                WHERE r.status='AGGREGATING' ORDER BY r.created,r.rowid LIMIT 1",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(sql_error)
            })?
            .resolve()
            .await?;
        if let Some(id) = next {
            self.aggregate_training(&id).await?;
        }
        Ok(())
    }

    async fn aggregate_training(&self, id: &str) -> Result<()> {
        let Ok(_worker) = self.fusion_reducer.try_lock() else {
            return Ok(());
        };
        let lookup = id.to_owned();
        let snapshot = self
            .store
            .read(Store::Fusion, move |tx| {
                let round = active_run(tx, &lookup)?;
                if round.status != "AGGREGATING" {
                    return Ok(None);
                }
                let output = accepted(tx, &round)?;
                Ok(Some((round, output)))
            })?
            .resolve()
            .await?;
        let Some((r, input)) = snapshot else {
            return Ok(());
        };
        let mut config = r.config.clone();
        let expected = value(
            &input
                .iter()
                .map(|c| (&c.id, c.artifact.sha256, c.tokens))
                .collect::<Vec<_>>(),
        )?;
        let file = r.spec.storage == WeightStorage::File;
        let original = self.store.fusion_weights()?.resolve().await?;
        let resolved = self.store.fusion_cas()?.resolve().await?;
        let base = Artifact {
            sha256: safe(&config["parent"])?,
            bytes: safe(&config["weight"]["bytes"])?,
        };
        let (mut output, metrics) = tokio::task::spawn_blocking(move || {
            let mut file_out = spool()?;
            let cas = if file { &original } else { &resolved };
            let base_file = cas.open_verified(base)?;
            let mut updates = Vec::new();
            for c in input {
                let data = cas.open_verified(c.artifact)?;
                updates.push((c, data));
            }
            let metrics = reduce(
                &r,
                read_source(base_file, base),
                updates,
                &mut file_out,
                true,
            )?;
            file_out.sync_all().map_err(io_failure)?;
            file_out.seek(SeekFrom::Start(0)).map_err(io_failure)?;
            Ok::<_, KvalahError>((file_out, metrics))
        })
        .await
        .map_err(|_| err(ErrorCode::Unavailable, "Fusion reducer process stopped"))??;
        let view = StreamLayout::index(&mut output, 32 << 30)?;
        let artifact = Artifact {
            sha256: view.sha256,
            bytes: view.bytes,
        };
        let layout = if file { Layout::Fusion } else { Layout::Legacy };
        let lookup = id.to_owned();
        let schema = self
            .store
            .read(Store::Fusion, move |tx| {
                Ok(active_run(tx, &lookup)?.spec.tensors)
            })?
            .resolve()
            .await?;
        let frozen = verify_file(&mut output, view.bytes, layout, Some(&schema))?;
        if frozen.sha256 != artifact.sha256 {
            return Err(err(
                ErrorCode::HashMismatch,
                "aggregated bytes changed during verification",
            ));
        }
        output.seek(SeekFrom::Start(0)).map_err(io_failure)?;
        if file {
            self.store.publish_fusion_weight(artifact, output)?
        } else {
            self.store.publish_fusion(artifact, output)?
        }
        .resolve()
        .await?;
        let id = id.to_owned();
        let at = self.now();
        self.training_write(move|tx,_|{
            let round=active_run(tx,&id)?;
            if round.status!="AGGREGATING"{return Ok(());}
            let contributors=accepted(tx,&round)?;
            if value(&contributors.iter().map(|c|(&c.id,c.artifact.sha256,c.tokens)).collect::<Vec<_>>())?!=expected{
                return Err(err(ErrorCode::Stale,"Fusion accepted updates changed during reduction"));
            }
            let head=round.config["registryHead"].as_u64().ok_or_else(||err(ErrorCode::InvalidSchema,"missing expert registry head"))?;
            let parent=round.config["parentVersion"].as_u64().ok_or_else(||err(ErrorCode::InvalidSchema,"missing expert parent version"))?;
            let frozen_saved=tx.query_row("SELECT frozen FROM checkpoints WHERE expert=? AND version=? AND hash=?",
                params![round.expert,parent,base.sha256.to_string()],|r|r.get::<_,String>(0)).map_err(sql_error)?;
            if frozen_saved!=frozen.frozen.to_string(){return Err(err(ErrorCode::FrozenAChanged,"reduction changed Frozen A"));}
            let next=head+1;
            if tx.execute("UPDATE experts SET version=?,status='EVALUATING' WHERE id=? AND version=? AND status='AGGREGATING'",
                params![next,round.expert,head]).map_err(sql_error)?!=1{return Err(err(ErrorCode::Stale,"Fusion expert head changed while reducing"));}
            record_layout(tx,file,&view)?;
            tx.execute("INSERT INTO checkpoints VALUES (?,?,?,?,?,?,?)",params![round.expert,next,artifact.sha256.to_string(),frozen_saved,
                base.sha256.to_string(),record(&metrics)?,at]).map_err(sql_error)?;
            tx.execute("INSERT INTO expert_events(expert,status,created) VALUES (?,'EVALUATING',?)",params![round.expert,at]).map_err(sql_error)?;
            tx.execute("UPDATE leases SET state='committed',result=json_set(result,'$.status','committed','$.checkpoint',?,'$.version',?)
                WHERE run=? AND round=? AND state='accepted'",params![artifact.sha256.to_string(),next,id,config["round"].as_u64()]).map_err(sql_error)?;
            config["committedPosition"]=config["next"].clone();
            config["plan"]["tokens"]=json!(config["tokens"].as_u64().unwrap_or(0)+config["plan"]["tokens"].as_u64().unwrap_or(0));
            config["evaluation"]=json!({"checkpoint":artifact.sha256,"version":next,"attempt":uuid()?});
            config["latestCommitted"]=json!({"sha256":artifact.sha256,"version":next});
            tx.execute("UPDATE runs SET status='EVALUATING',checkpoint=?,config=? WHERE id=?",
                params![artifact.sha256.to_string(),record(&config)?,id]).map_err(sql_error)?;
            Ok(())
        }).await
    }
}

fn accepted(tx: &Connection, round: &Round) -> Result<Vec<Candidate>> {
    let mut stmt=tx.prepare("SELECT id,device,result FROM leases WHERE state='accepted' AND run=? AND round=? ORDER BY id").map_err(sql_error)?;
    let read = stmt
        .query_map(params![round.id, round.config["round"].as_u64()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(sql_error)?;
    let mut result = Vec::new();
    let mut tokens = 0_u64;
    for row in read {
        let (id, device, raw) = row.map_err(sql_error)?;
        let r: Value = decode(&raw)?;
        let weight = r["tokens"]
            .as_u64()
            .filter(|n| *n > 0 && *n <= MAX_SAFE_INTEGER)
            .ok_or_else(|| {
                err(
                    ErrorCode::TokenMismatch,
                    "invalid accepted training token count",
                )
            })?;
        tokens = tokens
            .checked_add(weight)
            .ok_or_else(|| err(ErrorCode::TokenMismatch, "token sum overflow"))?;
        result.push(Candidate {
            id,
            device: device.parse()?,
            tokens: weight,
            artifact: Artifact {
                sha256: safe(&r["sha256"])?,
                bytes: safe(&r["bytes"])?,
            },
            mask: safe(&r["parameter_mask"])?,
        });
    }
    if round.config["quorum"] != result.len() || round.config["tokens"] != tokens {
        return Err(err(
            ErrorCode::TokenMismatch,
            "accepted generation differs from the confirmed round",
        ));
    }
    Ok(result)
}

fn measured(input: &Value, tokens: u64) -> Value {
    let mut values = serde_json::Map::new();
    for name in [
        "compute_ms",
        "download_ms",
        "upload_ms",
        "wall_ms",
        "model_load_ms",
        "peak_allocated_bytes",
        "peak_reserved_bytes",
        "mlx_peak_bytes",
    ] {
        if let Some(item) = input.get(name).filter(|v| {
            v.as_f64()
                .is_some_and(|n| (0.0..=MAX_SAFE_INTEGER as f64).contains(&n))
        }) {
            values.insert(name.into(), item.clone());
        }
    }
    if values.is_empty() {
        return Value::Null;
    }
    for (key, millis) in [
        ("compute_tokens_per_s", "compute_ms"),
        ("end_to_end_tokens_per_s", "wall_ms"),
    ] {
        if let Some(n) = values
            .get(millis)
            .and_then(Value::as_f64)
            .filter(|n| *n > 0.0)
        {
            let rate = tokens as f64 * 1000.0 / n;
            if rate.is_finite() {
                values.insert(key.into(), json!(rate));
            }
        }
    }
    values.insert("source".into(), json!("worker"));
    values.insert("supervised_tokens".into(), json!(tokens));
    Value::Object(values)
}
