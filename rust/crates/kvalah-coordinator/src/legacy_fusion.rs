//! Compatibility lane for separately enabled, manually signed Fusion grants.
use super::*;
use crate::{enrollment::Device, evaluation::safe};
use kvalah_core::{DeviceId, Sha256Digest};
use kvalah_fusion::registry::{Registry, Status, WeightStorage};
use kvalah_protocol::tensors::{Layout, header_from_bytes, verify_file};
use kvalah_security::{EnvelopeKind, verify_envelope};
use kvalah_storage::{Artifact, StreamLayout};
use serde_json::json;
use std::io::{Cursor, Read};

const MAX_RESULT: usize = 64 * 1024;

fn checked(input: &str, key: &str, device: &DeviceId, now: u64) -> Result<Value> {
    let public = PublicIdentity::from_spki_b64(key)?;
    let proof = verify_envelope(input.as_bytes(), &public)?;
    let m: Value = serde_json::from_slice(proof.canonical_payload())
        .map_err(|_| err(ErrorCode::InvalidSchema, "invalid manual Fusion grant"))?;
    if proof.kind() != &EnvelopeKind::Manifest
        || m["kind"] != "assignment"
        || m["device"] != device.as_str()
        || !m["id"].as_str().is_some_and(crate::api::uuid)
        || m["expires"]
            .as_u64()
            .is_none_or(|n| n <= now || n > kvalah_core::MAX_SAFE_INTEGER)
    {
        return Err(err(
            ErrorCode::ForbiddenScope,
            "Fusion grant expired or is bound to another Worker",
        ));
    }
    let _: Sha256Digest = safe(&m["schema"])?;
    let _: Sha256Digest = safe(&m["parent"])?;
    let a = m["artifacts"]
        .as_array()
        .filter(|v| (1..=64).contains(&v.len()))
        .ok_or_else(|| err(ErrorCode::InvalidSchema, "invalid Fusion grant artifacts"))?;
    for p in a {
        if !matches!(
            p["kind"].as_str(),
            Some(
                "backbone"
                    | "tokenizer"
                    | "expert"
                    | "expert-config"
                    | "train"
                    | "architecture"
                    | "runtime-lock"
            )
        ) || p["source"]
            .as_str()
            .is_none_or(|s| s.trim().is_empty() || s.encode_utf16().count() > 256)
        {
            return Err(err(ErrorCode::InvalidSchema, "invalid granted artifact"));
        }
        stream(p)?.validate()?;
    }
    Ok(m)
}

fn stream(p: &Value) -> Result<StreamLayout> {
    safe(
        &json!({"sha256":p["sha256"],"bytes":p["bytes"],"chunk_bytes":p["chunk_bytes"],"parts":p["parts"]}),
    )
}

fn active(tx: &Connection, device: &DeviceId, at: u64) -> Result<(String, String, Value)> {
    let key: String = tx
        .query_row(
            "SELECT value FROM settings WHERE key='kvalah.rust.legacy_fusion.key'",
            [],
            |r| r.get(0),
        )
        .map_err(sql_error)?;
    let wire: String = tx
        .query_row(
            "SELECT envelope FROM kvalah_rust_fusion_grants_v1 WHERE device=?",
            [device.as_str()],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or_else(|| err(ErrorCode::NotFound, "no expert assigned"))?;
    let manifest = checked(&wire, &key, device, at)?;
    Ok((key, wire, manifest))
}

impl Coordinator {
    pub async fn enable_legacy_fusion(&self, public: String) -> Result<()> {
        PublicIdentity::from_spki_b64(&public)?;
        self.store.transaction(Store::Fusion,move|tx|{
            tx.execute_batch("CREATE TABLE IF NOT EXISTS kvalah_rust_fusion_grants_v1(device TEXT PRIMARY KEY,envelope TEXT NOT NULL);
                CREATE TABLE IF NOT EXISTS kvalah_rust_fusion_grant_results_v1(id TEXT PRIMARY KEY,receipt TEXT NOT NULL);").map_err(sql_error)?;
            let old:Option<String>=tx.query_row("SELECT value FROM settings WHERE key='kvalah.rust.legacy_fusion.key'",[],|r|r.get(0))
                .optional().map_err(sql_error)?;
            if old.as_ref().is_some_and(|key|key!=&public){
                return Err(err(ErrorCode::Conflict,"manual grant authority differs from the verified profile"));
            }
            tx.execute("INSERT OR IGNORE INTO settings VALUES ('kvalah.rust.legacy_fusion.key',?)",[public]).map_err(sql_error)?;
            Ok(())
        })?.resolve().await?;
        self.legacy_fusion_enabled.store(true, Ordering::Release);
        Ok(())
    }

    async fn grants<T: Send + 'static>(
        &self,
        op: impl FnOnce(&Connection, &Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if !self.legacy_fusion_enabled.load(Ordering::Acquire) {
            return Err(err(
                ErrorCode::NotFound,
                "manual Fusion grants are disabled",
            ));
        }
        self.store
            .transaction_with_context(Store::Fusion, Store::Coordinator, move |fusion, coord| {
                op(fusion, coord)
            })?
            .resolve()
            .await
    }

    pub async fn install_legacy_fusion_grant(
        &self,
        device: DeviceId,
        grant: Value,
    ) -> Result<Value> {
        let clock = self.clock.clone();
        self.grants(move|tx,coord|{
            Device::get(coord,&device,false)?;
            let key:String=tx.query_row("SELECT value FROM settings WHERE key='kvalah.rust.legacy_fusion.key'",[],|r|r.get(0)).map_err(sql_error)?;
            let wire=record(&grant)?;
            let f=checked(&wire,&key,&device,clock())?;
            tx.execute("INSERT INTO kvalah_rust_fusion_grants_v1 VALUES (?,?) ON CONFLICT(device) DO UPDATE SET envelope=excluded.envelope",
                params![device.as_str(),wire]).map_err(sql_error)?;
            Ok(json!({"id":f["id"]}))
        }).await
    }

    pub async fn revoke_legacy_fusion_grant(&self, device: DeviceId) -> Result<()> {
        self.grants(move |tx, _| {
            tx.execute(
                "DELETE FROM kvalah_rust_fusion_grants_v1 WHERE device=?",
                [device.as_str()],
            )
            .map_err(sql_error)?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn legacy_fusion_assignment(&self, device: DeviceId) -> Result<Value> {
        let clock = self.clock.clone();
        self.grants(move |tx, coord| {
            Device::get(coord, &device, false)?;
            let (key, wire, _) = active(tx, &device, clock())?;
            Ok(json!({"envelope":decode::<Value>(&wire)?,"publicKey":key}))
        })
        .await
    }

    pub(crate) async fn legacy_fusion_part(
        &self,
        device: DeviceId,
        id: String,
        part: Sha256Digest,
    ) -> Result<Vec<u8>> {
        let clock = self.clock.clone();
        let (layout, index, weights) = self
            .grants(move |tx, coord| {
                Device::get(coord, &device, false)?;
                let (_, _, m) = active(tx, &device, clock())?;
                if m["id"] != id {
                    return Err(err(ErrorCode::ForbiddenScope, "Fusion grant was replaced"));
                }
                for p in m["artifacts"].as_array().expect("checked grant") {
                    let layout = stream(p)?;
                    if let Some(index) = layout.parts.iter().position(|value| value.sha256 == part)
                    {
                        let weights = p["stream"] == true
                            && tx
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM weight_files WHERE hash=?)",
                                    [layout.sha256.to_string()],
                                    |r| r.get::<_, bool>(0),
                                )
                                .map_err(sql_error)?;
                        return Ok((layout, index, weights));
                    }
                }
                Err(err(ErrorCode::ForbiddenScope, "part is outside this grant"))
            })
            .await?;
        let cas = if weights {
            self.store.fusion_weights()?
        } else {
            self.store.fusion_cas()?
        }
        .resolve()
        .await?;
        tokio::task::spawn_blocking(move || {
            if weights {
                return cas.read_part(&layout, index);
            }
            let part = layout.parts[index];
            let mut bytes = Vec::new();
            cas.download(part, &mut bytes)?;
            Ok(bytes)
        })
        .await
        .map_err(|_| {
            err(
                ErrorCode::Unavailable,
                "manual Fusion artifact reader stopped",
            )
        })?
    }

    pub(crate) async fn legacy_fusion_result(
        &self,
        device: DeviceId,
        id: String,
        hash: Sha256Digest,
        tokens: u64,
        body: Vec<u8>,
    ) -> Result<Value> {
        let context = (device.clone(), id.clone(), self.clock.clone());
        let f = self
            .grants(move |tx, coord| {
                let (device, id, clock) = context;
                Device::get(coord, &device, false)?;
                let (_, _, f) = active(tx, &device, clock())?;
                if f["id"] != id {
                    return Err(err(ErrorCode::ForbiddenScope, "Fusion grant was replaced"));
                }
                Ok(f)
            })
            .await?;
        if body.len() > MAX_RESULT
            || tokens == 0
            || tokens > kvalah_core::MAX_SAFE_INTEGER
            || f["job"]["tokens"] != tokens
            || sha256(&body) != hash
        {
            return Err(err(
                ErrorCode::InvalidSchema,
                "manual result does not match its signed grant",
            ));
        }
        let registry = Registry::new(self.store.clone());
        let expert = registry.get(safe(&f["expert"])?, None).await?;
        if expert.spec.storage != WeightStorage::Buffer
            || !matches!(
                expert.status,
                Status::Ready | Status::Training | Status::Aggregating
            )
            || f["schema"] != json!(expert.spec.schema_sha256)
            || expert
                .checkpoint
                .as_ref()
                .is_none_or(|c| f["parent"] != json!(c.hash))
        {
            return Err(err(
                ErrorCode::Stale,
                "expert checkpoint changed or is unavailable",
            ));
        }
        let mut base = Vec::new();
        registry
            .open_checkpoint(&expert)
            .await?
            .read_to_end(&mut base)
            .map_err(|_| {
                err(
                    ErrorCode::Unavailable,
                    "could not read manual Fusion parent",
                )
            })?;
        let trained = expert
            .spec
            .tensors
            .iter()
            .filter(|t| t.trainable)
            .cloned()
            .collect::<Vec<_>>();
        verify_file(
            &mut Cursor::new(&body),
            body.len() as u64,
            Layout::Legacy,
            Some(&trained),
        )?;
        let expected = header_from_bytes(&base, Layout::Legacy, 64 << 20)?;
        let delta = header_from_bytes(&body, Layout::Legacy, MAX_RESULT as u64)?;
        let mut norm = 0.0;
        for item in delta.tensors {
            let prior = expected
                .tensors
                .iter()
                .find(|t| t.name == item.name)
                .ok_or_else(|| err(ErrorCode::InvalidTensor, "update tensor not in parent"))?;
            let old = &base[prior.start as usize..(prior.start + prior.bytes) as usize];
            let new = &body[item.start as usize..(item.start + item.bytes) as usize];
            for (o, p) in old.as_chunks::<4>().0.iter().zip(new.as_chunks::<4>().0) {
                let step = f64::from(f32::from_le_bytes(*o)) - f64::from(f32::from_le_bytes(*p));
                norm += step * step;
            }
        }
        if !norm.is_finite() || norm.sqrt() > 1024.0 {
            return Err(err(
                ErrorCode::UpdateNormLimit,
                "manual Fusion update exceeds norm limit",
            ));
        }
        self.store
            .publish_fusion(
                Artifact {
                    sha256: hash,
                    bytes: body.len() as u64,
                },
                Cursor::new(body),
            )?
            .resolve()
            .await?;
        let clock = self.clock.clone();
        self.grants(move|tx,coord|{
            Device::get(coord,&device,false)?;
            let (_,_,current)=active(tx,&device,clock())?;
            if canonical(&current)?!=canonical(&f)?{return Err(err(ErrorCode::ForbiddenScope,"Fusion grant was replaced"));}
            let digest=tx.query_row("SELECT c.hash FROM experts e JOIN checkpoints c ON c.expert=e.id AND c.version=e.version
                WHERE e.id=? AND e.status IN ('READY','TRAINING','AGGREGATING')",[&expert.id],|r|r.get::<_,String>(0)).optional().map_err(sql_error)?;
            if digest.as_deref()!=current["parent"].as_str(){return Err(err(ErrorCode::Stale,"expert checkpoint changed"));}
            let old:Option<String>=tx.query_row("SELECT receipt FROM kvalah_rust_fusion_grant_results_v1 WHERE id=?",[&id],|r|r.get(0)).optional().map_err(sql_error)?;
            if let Some(old)=old{
                let value:Value=decode(&old)?;
                if value["sha256"]!=json!(hash){return Err(err(ErrorCode::DuplicateDifferent,"assignment already has another result"));}
                return Ok(value);
            }
            let n:u64=tx.query_row("SELECT count(*) FROM kvalah_rust_fusion_grant_results_v1",[],|r|r.get(0)).map_err(sql_error)?;
            if n>=256{return Err(err(ErrorCode::RateLimited,"manual Fusion result queue is full"));}
            let result=json!({"status":"accepted","id":id,"device":device,"expert":expert.id,"parent":current["parent"],
                "schema":expert.spec.schema_sha256,"tokens":tokens,"sha256":hash});
            tx.execute("INSERT INTO kvalah_rust_fusion_grant_results_v1 VALUES (?,?)",params![id,record(&result)?]).map_err(sql_error)?;
            Ok(result)
        }).await
    }
}
