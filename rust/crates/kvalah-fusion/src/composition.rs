use crate::{
    canonical, error,
    registry::{self, Base, ExpertVersion, Status},
};
use kvalah_core::{ErrorCode, MAX_SAFE_INTEGER, Result, Sha256Digest, Timestamp};
use kvalah_protocol::{
    hash::sha256,
    tensors::{Layout, TensorSpec, verify_file},
};
use kvalah_security::{EnvelopeKind, PublicIdentity, verify_envelope};
use kvalah_storage::{Artifact, Storage, Store, sql_error};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Cursor,
};

pub mod jobs;

const LIMIT: usize = 4 << 20;
const WEIGHT_LIMIT: u64 = 64 << 20;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExpertRef {
    pub id: String,
    pub version: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Routing {
    Static,
    Domain,
    Request,
    Token,
    DomainInformed,
    Uniform,
    Random,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Router {
    pub mode: Routing,
    pub top_k: usize,
    pub sha256: Option<Sha256Digest>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Loop {
    pub start: u64,
    pub end: u64,
    pub passes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<Sha256Digest>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Recipe {
    pub base: Base,
    pub experts: Vec<ExpertRef>,
    pub router: Router,
    #[serde(rename = "loop")]
    pub loop_config: Loop,
}

impl Recipe {
    fn validate(&self) -> Result<()> {
        let l = &self.loop_config;
        if self.experts.is_empty()
            || self.experts.len() > 4096
            || !(1..=1024).contains(&self.base.layers)
            || !(1..=32768).contains(&self.base.width)
            || !(1..=MAX_SAFE_INTEGER).contains(&self.base.parameters)
            || !(1..=4).contains(&l.passes)
            || l.end > self.base.layers
            || l.start > l.end
            || l.passes > 1 && l.start == l.end
            || l.passes == 1 && l.sha256.is_some()
            || !matches!(self.router.top_k, 1 | 2 | 4)
            || self
                .experts
                .iter()
                .any(|e| !(1..=MAX_SAFE_INTEGER).contains(&e.version))
        {
            return Err(error(
                ErrorCode::InvalidSchema,
                "invalid Expert Fusion composition configuration",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Serialize)]
pub struct Composition {
    pub hash: Sha256Digest,
    pub status: String,
    pub parent: Option<Sha256Digest>,
    pub envelope: Value,
    pub assessment: Option<Value>,
}

#[derive(Debug)]
pub struct PublishedWeight {
    pub sha256: Sha256Digest,
    pub file: File,
}

/// Verified open artifact handles for one exact published composition.
#[derive(Debug)]
pub struct PublishedInputs {
    pub composition: Composition,
    pub experts: Vec<(registry::Spec, PublishedWeight)>,
    pub router: Router,
    pub loop_config: Loop,
    pub router_weights: Option<PublishedWeight>,
    pub loop_weights: Option<PublishedWeight>,
}

#[derive(Serialize)]
pub struct Scores {
    #[serde(skip)]
    pub split: crate::evaluation::Split,
    pub dataset_sha256: Sha256Digest,
    pub control_nll: f64,
    pub candidate_nll: f64,
    pub experts: Vec<ExpertScore>,
}

#[derive(Deserialize, Serialize)]
pub struct ExpertScore {
    pub key: String,
    pub control_nll: f64,
    pub candidate_nll: f64,
}

pub struct CompositionRegistry {
    store: Storage,
}

impl CompositionRegistry {
    pub fn new(store: Storage) -> Self {
        Self { store }
    }

    pub async fn get(&self, hash: Sha256Digest) -> Result<Composition> {
        self.store
            .read(Store::Fusion, move |db| find(db, hash))?
            .resolve()
            .await
    }

    pub async fn assemble(
        &self,
        recipe: Recipe,
        at: Timestamp,
        sign: impl FnOnce(&Value) -> Result<String> + Send + 'static,
    ) -> Result<Composition> {
        recipe.validate()?;
        let checked = recipe.clone();
        let experts = self
            .store
            .read(Store::Fusion, move |db| experts(db, &checked))?
            .resolve()
            .await?;
        let store = self.store.fusion_cas()?.resolve().await?;
        for (hash, tensors) in [
            (recipe.router.sha256, router_schema(&experts, &recipe.base)),
            (recipe.loop_config.sha256, loop_schema(&recipe.loop_config)),
        ] {
            if let Some(hash) = hash {
                let mut file = store.open_digest(hash, WEIGHT_LIMIT)?;
                let bytes = file
                    .metadata()
                    .map_err(|_| {
                        error(
                            ErrorCode::Unavailable,
                            "composition weight metadata missing",
                        )
                    })?
                    .len();
                if verify_file(&mut file, bytes, Layout::Legacy, Some(&tensors))?.sha256 != hash {
                    return Err(error(
                        ErrorCode::HashMismatch,
                        "composition parameter bytes changed",
                    ));
                }
            }
        }
        self.store.transaction(Store::Fusion,move|db|{
            let experts=self::experts(db,&recipe)?;
            let parent=active(db)?;
            let refs=experts.iter().map(|e|json!({"id":e.id,"version":e.version,"key":e.spec.key,
                "sha256":e.checkpoint.as_ref().expect("validated checkpoint").hash,"schema_sha256":e.spec.schema_sha256,
                "kind":e.spec.kind,"rank":e.spec.rank,"alpha":e.spec.alpha,"layers":e.spec.layers})).collect::<Vec<_>>();
            let stat=stats(&recipe,&experts)?;
            let manifest=json!({"format":"kvalah-expert-fusion/v1","kind":"composition","parent":parent,
                "base":recipe.base,"experts":refs,"router":recipe.router,"loop":recipe.loop_config,"stats":stat});
            let digest=sha256(&canonical(&manifest,LIMIT)?);
            let envelope=json!({"signature":sign(&manifest)?,"manifest":manifest});
            db.execute("INSERT OR IGNORE INTO compositions VALUES (?,?,?,?,?)",
                params![digest.to_string(),encode(&envelope)?,"CANDIDATE",parent.map(|v|v.to_string()),at.get()]).map_err(sql_error)?;
            find(db,digest)
        })?.resolve().await
    }

    pub async fn import(
        &self,
        envelope: &[u8],
        key: &PublicIdentity,
        weights: BTreeMap<String, Vec<u8>>,
        at: Timestamp,
        sign: impl FnOnce(&Value) -> Result<String> + Send + 'static,
    ) -> Result<Composition> {
        let signed = verify_envelope(envelope, key)?;
        let m = manifest(&signed)?;
        let imported: Vec<Imported> = read_value(&m["experts"])?;
        if imported.is_empty() || imported.len() > 16 {
            return Err(error(
                ErrorCode::InvalidSchema,
                "production composition expects 1 to 16 experts",
            ));
        }
        let base: Base = read_value(&m["base"])?;
        let router: Router = read_value(&m["router"])?;
        let loop_config: Loop = read_value(&m["loop"])?;
        inference_weights(&router, imported.len())?;
        let refs=self.store.read(Store::Fusion,move|db|{
            let mut refs=Vec::new();
            for source in imported{
                let mut raw=db.prepare("SELECT expert,version FROM checkpoints WHERE hash=? ORDER BY expert,version").map_err(sql_error)?;
                let versions=raw.query_map([source.sha256.to_string()],|r|Ok((r.get::<_,String>(0)?,r.get::<_,u64>(1)?))).map_err(sql_error)?;
                let mut found=None;
                for version in versions{
                    let (id,version)=version.map_err(sql_error)?;
                    let e=registry::find(db,&id,Some(version))?;
                    if e.spec.key==source.key&&e.spec.schema_sha256==source.schema_sha256&&valid(&e){
                        found=Some(ExpertRef{id,version});break;
                    }
                }
                refs.push(found.ok_or_else(||error(ErrorCode::NotFound,"locally validated expert checkpoint missing"))?);
            }
            Ok(refs)
        })?.resolve().await?;
        let recipe = Recipe {
            base,
            experts: refs,
            router,
            loop_config,
        };
        recipe.validate()?;
        let checked = recipe.clone();
        let experts = self
            .store
            .read(Store::Fusion, move |db| experts(db, &checked))?
            .resolve()
            .await?;
        let mut weights = weights;
        for (name, hash, schema) in [
            (
                "router",
                recipe.router.sha256,
                router_schema(&experts, &recipe.base),
            ),
            (
                "loop",
                recipe.loop_config.sha256,
                loop_schema(&recipe.loop_config),
            ),
        ] {
            match (hash, weights.remove(name)) {
                (None, None) => (),
                (Some(hash), Some(bytes)) => {
                    if bytes.len() as u64 > WEIGHT_LIMIT
                        || verify_file(
                            &mut Cursor::new(&bytes),
                            bytes.len() as u64,
                            Layout::Legacy,
                            Some(&schema),
                        )?
                        .sha256
                            != hash
                    {
                        return Err(error(
                            ErrorCode::HashMismatch,
                            "signed composition weight identity differs",
                        ));
                    }
                    self.store
                        .publish_fusion(
                            Artifact {
                                sha256: hash,
                                bytes: bytes.len() as u64,
                            },
                            Cursor::new(bytes),
                        )?
                        .resolve()
                        .await?;
                }
                _ => {
                    return Err(error(
                        ErrorCode::InvalidSchema,
                        "missing or unexpected composition parameters",
                    ));
                }
            }
        }
        if !weights.is_empty() {
            return Err(error(
                ErrorCode::InvalidSchema,
                "unexpected composition parameters",
            ));
        }
        self.assemble(recipe, at, sign).await
    }

    pub async fn assess(&self, hash: Sha256Digest, value: Scores) -> Result<Composition> {
        if value.split != crate::evaluation::Split::Validation {
            return Err(error(
                ErrorCode::ForbiddenScope,
                "composition assessment requires Validation",
            ));
        }
        self.store
            .transaction(Store::Fusion, move |db| {
                let record = find(db, hash)?;
                if record.status != "CANDIDATE" {
                    return Err(error(
                        ErrorCode::Conflict,
                        "only a candidate can be assessed",
                    ));
                }
                let valid_scores =
                    |c: f64, t: f64| c.is_finite() && t.is_finite() && c > 0.0 && t > 0.0;
                let refs: Vec<ExpertRef> = read_value(&record.envelope["manifest"]["experts"])?;
                let mut keys = BTreeSet::new();
                for reference in refs {
                    let e = registry::find(db, &reference.id, Some(reference.version))?;
                    if e.spec.dataset_sha256 == value.dataset_sha256 {
                        return Err(error(
                            ErrorCode::ForbiddenScope,
                            "Train manifest cannot drive composition acceptance",
                        ));
                    }
                    keys.insert(e.spec.key);
                }
                let observed: BTreeSet<_> = value.experts.iter().map(|s| s.key.clone()).collect();
                if observed != keys
                    || observed.len() != value.experts.len()
                    || !valid_scores(value.control_nll, value.candidate_nll)
                    || value
                        .experts
                        .iter()
                        .any(|s| !valid_scores(s.control_nll, s.candidate_nll))
                {
                    return Err(error(
                        ErrorCode::InvalidSchema,
                        "composition lacks complete per-expert Validation",
                    ));
                }
                let passed = value.candidate_nll <= value.control_nll * 1.01
                    && value
                        .experts
                        .iter()
                        .all(|s| s.candidate_nll <= s.control_nll * 1.01);
                db.execute(
                    "INSERT OR REPLACE INTO assessments VALUES (?,?,?)",
                    params![hash.to_string(), encode(&value)?, passed],
                )
                .map_err(sql_error)?;
                if passed {
                    db.execute(
                        "UPDATE compositions SET status='VALIDATED' WHERE hash=?",
                        [hash.to_string()],
                    )
                    .map_err(sql_error)?;
                }
                find(db, hash)
            })?
            .resolve()
            .await
    }

    pub async fn publish(
        &self,
        hash: Sha256Digest,
        key: PublicIdentity,
        at: Timestamp,
    ) -> Result<Composition> {
        self.store
            .transaction(Store::Fusion, move |db| {
                let c = find(db, hash)?;
                let m = verified(&c, &key)?;
                if c.status != "VALIDATED"
                    || !c.assessment.as_ref().is_some_and(|v| v["passed"] == true)
                    || c.parent != active(db)?
                {
                    return Err(error(
                        ErrorCode::Conflict,
                        "composition is unvalidated or refers to an old active parent",
                    ));
                }
                let refs: Vec<Imported> = read_value(&m["experts"])?;
                for r in refs {
                    let e = registry::find(db, &r.id, Some(r.version))?;
                    ensure_ref(&r, &e)?;
                    let head = registry::find(db, &r.id, None)?;
                    if head.version == r.version {
                        match head.status {
                            Status::Validated => {
                                registry::change(
                                    db,
                                    &r.id,
                                    Status::Validated,
                                    Status::Integrating,
                                    at,
                                )?;
                                registry::change(
                                    db,
                                    &r.id,
                                    Status::Integrating,
                                    Status::Published,
                                    at,
                                )?;
                            }
                            Status::Integrating => registry::change(
                                db,
                                &r.id,
                                Status::Integrating,
                                Status::Published,
                                at,
                            )?,
                            Status::Published => (),
                            _ => return Err(error(ErrorCode::Conflict, "expert is unavailable")),
                        }
                    }
                }
                db.execute(
                    "UPDATE compositions SET status='PUBLISHED' WHERE hash=?",
                    [hash.to_string()],
                )
                .map_err(sql_error)?;
                set_active(db, hash)?;
                find(db, hash)
            })?
            .resolve()
            .await
    }

    pub async fn published(&self, key: PublicIdentity, model: Sha256Digest) -> Result<Composition> {
        self.store
            .read(Store::Fusion, move |db| {
                Ok(checked_publication(db, &key, model)?.0)
            })?
            .resolve()
            .await
    }

    pub async fn open_published(
        &self,
        key: PublicIdentity,
        model: Sha256Digest,
    ) -> Result<PublishedInputs> {
        self.open_published_bounded(key, model, usize::MAX, u64::MAX)
            .await
    }

    pub async fn open_published_bounded(
        &self,
        key: PublicIdentity,
        model: Sha256Digest,
        max_experts: usize,
        max_artifact_bytes: u64,
    ) -> Result<PublishedInputs> {
        let (composition, experts, router, loop_config) = self
            .store
            .read(Store::Fusion, move |db| {
                checked_publication(db, &key, model)
            })?
            .resolve()
            .await?;
        if experts.len() > max_experts {
            return Err(error(
                ErrorCode::TooLarge,
                "composition exceeds the runtime expert limit",
            ));
        }
        let registry = registry::Registry::new(self.store.clone());
        let mut opened = Vec::with_capacity(experts.len());
        for version in experts {
            let sha256 = version
                .checkpoint
                .as_ref()
                .expect("verified expert ref")
                .hash;
            let file = registry
                .open_checkpoint_bounded(&version, max_artifact_bytes)
                .await?;
            opened.push((version.spec, PublishedWeight { sha256, file }));
        }
        let cas = self.store.fusion_cas()?.resolve().await?;
        let open = |hash: Option<Sha256Digest>| -> Result<Option<PublishedWeight>> {
            hash.map(|sha256| {
                Ok(PublishedWeight {
                    sha256,
                    file: cas.open_digest(sha256, WEIGHT_LIMIT.min(max_artifact_bytes))?,
                })
            })
            .transpose()
        };
        let router_weights = open(router.sha256)?;
        let loop_weights = open(loop_config.sha256)?;
        Ok(PublishedInputs {
            composition,
            experts: opened,
            router,
            loop_config,
            router_weights,
            loop_weights,
        })
    }

    pub async fn rollback(&self, hash: Sha256Digest, key: PublicIdentity) -> Result<Composition> {
        self.store
            .transaction(Store::Fusion, move |db| {
                let target = find(db, hash)?;
                let head = active(db)?.filter(|v| *v != hash).ok_or_else(|| {
                    error(ErrorCode::Conflict, "choose a previous published version")
                })?;
                if target.status != "PUBLISHED" {
                    return Err(error(ErrorCode::Conflict, "choose a published composition"));
                }
                let manifest = verified(&target, &key)?;
                for reference in read_value::<Vec<Imported>>(&manifest["experts"])? {
                    let expert = registry::find(db, &reference.id, Some(reference.version))?;
                    ensure_ref(&reference, &expert)?;
                }
                let mut seen = BTreeSet::new();
                let mut parent = find(db, head)?.parent;
                while let Some(id) = parent {
                    if id == hash {
                        db.execute(
                            "UPDATE compositions SET status='ROLLED_BACK' WHERE hash=?",
                            [head.to_string()],
                        )
                        .map_err(sql_error)?;
                        set_active(db, hash)?;
                        return Ok(target);
                    }
                    if !seen.insert(id.to_string()) || seen.len() > 4096 {
                        return Err(error(
                            ErrorCode::HashMismatch,
                            "invalid composition ancestry",
                        ));
                    }
                    parent = find(db, id)?.parent;
                }
                Err(error(ErrorCode::Conflict, "rollback requires an ancestor"))
            })?
            .resolve()
            .await
    }
}

#[derive(Deserialize)]
struct Imported {
    id: String,
    version: u64,
    key: String,
    sha256: Sha256Digest,
    schema_sha256: Sha256Digest,
}

fn checked_publication(
    db: &Connection,
    key: &PublicIdentity,
    model: Sha256Digest,
) -> Result<(Composition, Vec<ExpertVersion>, Router, Loop)> {
    let id =
        active(db)?.ok_or_else(|| error(ErrorCode::NotFound, "no active Fusion composition"))?;
    let c = find(db, id)?;
    let m = verified(&c, key)?;
    if c.status != "PUBLISHED"
        || !c.assessment.as_ref().is_some_and(|v| v["passed"] == true)
        || m["base"]["backbone_sha256"] != json!(model)
    {
        return Err(error(
            ErrorCode::ModelUnverified,
            "published composition differs from verified model",
        ));
    }
    let recipe: Recipe = read_value(&m)?;
    recipe.validate()?;
    let refs: Vec<Imported> = read_value(&m["experts"])?;
    inference_weights(&recipe.router, refs.len())?;
    let mut experts = Vec::with_capacity(refs.len());
    for reference in refs {
        let expert = registry::find(db, &reference.id, Some(reference.version))?;
        ensure_ref(&reference, &expert)?;
        if canonical(&expert.spec.base, LIMIT)? != canonical(&recipe.base, LIMIT)? {
            return Err(error(
                ErrorCode::ModelUnverified,
                "published expert has a different base model",
            ));
        }
        experts.push(expert);
    }
    Ok((c, experts, recipe.router, recipe.loop_config))
}

fn valid(e: &ExpertVersion) -> bool {
    e.status != Status::Archived
        && e.checkpoint
            .as_ref()
            .is_some_and(|cp| cp.assessment.as_ref().is_some_and(|v| v["passed"] == true))
}

fn ensure_ref(reference: &Imported, e: &ExpertVersion) -> Result<()> {
    if !valid(e)
        || e.spec.key != reference.key
        || e.spec.schema_sha256 != reference.schema_sha256
        || e.checkpoint
            .as_ref()
            .is_none_or(|cp| cp.hash != reference.sha256)
    {
        return Err(error(
            ErrorCode::HashMismatch,
            "expert checkpoint differs from the published composition",
        ));
    }
    Ok(())
}

fn experts(db: &Connection, recipe: &Recipe) -> Result<Vec<ExpertVersion>> {
    let key = canonical(&recipe.base, LIMIT)?;
    let mut names = BTreeSet::new();
    let mut out = Vec::new();
    for reference in &recipe.experts {
        let expert = registry::find(db, &reference.id, Some(reference.version))?;
        if !valid(&expert)
            || canonical(&expert.spec.base, LIMIT)? != key
            || !names.insert(expert.spec.key.clone())
        {
            return Err(error(
                ErrorCode::InvalidSchema,
                "composition requires distinct validated experts with the same base model",
            ));
        }
        out.push(expert);
    }
    Ok(out)
}

fn router_schema(experts: &[ExpertVersion], base: &Base) -> Vec<TensorSpec> {
    experts
        .iter()
        .flat_map(|e| {
            e.spec.layers.iter().map(move |i| TensorSpec {
                name: format!("router.layers.{i}.{}", e.spec.key),
                shape: vec![base.width],
                dtype: "F32".into(),
                trainable: true,
            })
        })
        .collect()
}

fn loop_schema(config: &Loop) -> Vec<TensorSpec> {
    if config.passes <= 1 {
        Vec::new()
    } else {
        vec![TensorSpec {
            name: "loop.gates".into(),
            shape: vec![config.passes - 1],
            dtype: "F32".into(),
            trainable: true,
        }]
    }
}

fn stats(recipe: &Recipe, experts: &[ExpertVersion]) -> Result<Value> {
    let mut layers = vec![BTreeMap::new(); recipe.base.layers as usize];
    let mut trainable = 0_u128;
    let mut parameters = u128::from(recipe.base.parameters);
    for e in experts {
        for t in &e.spec.tensors {
            let index = t
                .name
                .split('.')
                .nth(1)
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|n| *n < layers.len())
                .ok_or_else(|| {
                    error(
                        ErrorCode::InvalidTensor,
                        "expert tensor is outside the base model",
                    )
                })?;
            let n = t.shape.iter().map(|v| u128::from(*v)).product::<u128>();
            *layers[index].entry(&e.id).or_insert(0_u128) += n;
            parameters += n;
            if t.trainable {
                trainable += n;
            }
        }
    }
    let loop_gates = recipe.loop_config.passes - 1;
    let router_width = u128::from(recipe.base.width);
    let overhead = u128::from(loop_gates)
        + layers
            .iter()
            .map(|m| m.len() as u128 * router_width)
            .sum::<u128>();
    let top_k = if recipe.router.mode == Routing::Uniform {
        experts.len()
    } else {
        recipe.router.top_k
    };
    let active = layers
        .into_iter()
        .map(|map| {
            let mut sizes = map.into_values().collect::<Vec<_>>();
            sizes.sort_unstable_by(|a, b| b.cmp(a));
            sizes.into_iter().take(top_k).sum::<u128>()
        })
        .sum::<u128>()
        + u128::from(recipe.base.parameters)
        + overhead;
    let count = |n| {
        u64::try_from(n)
            .ok()
            .filter(|n| *n <= MAX_SAFE_INTEGER)
            .ok_or_else(|| {
                error(
                    ErrorCode::TooLarge,
                    "composition dimensions exceed the exact integer range",
                )
            })
    };
    Ok(
        json!({"parameters":count(parameters+overhead)?,"trainable":count(trainable+overhead)?,
        "active_upper_bound":count(active)?,"logical_layers":recipe.base.layers+(recipe.loop_config.end-recipe.loop_config.start)*loop_gates,
        "fp32_trainable_bytes":count((trainable+overhead)*4)?,"adamw_state_bytes":count((trainable+overhead)*8)?}),
    )
}

fn inference_weights(router: &Router, experts: usize) -> Result<()> {
    if !(1..=16).contains(&experts)
        || !matches!(router.mode, Routing::Uniform | Routing::Token)
        || router.mode == Routing::Token && router.sha256.is_none()
    {
        return Err(error(
            ErrorCode::CheckpointIncompatible,
            "production runtime requires supported routing and saved Router weights",
        ));
    }
    Ok(())
}

fn active(db: &Connection) -> Result<Option<Sha256Digest>> {
    db.query_row("SELECT value FROM settings WHERE key='active'", [], |r| {
        r.get::<_, String>(0)
    })
    .optional()
    .map_err(sql_error)?
    .map(|value| value.parse())
    .transpose()
}

fn set_active(db: &Connection, hash: Sha256Digest) -> Result<()> {
    db.execute("INSERT INTO settings VALUES ('active',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[hash.to_string()]).map_err(sql_error)?;
    Ok(())
}

fn find(db: &Connection, hash: Sha256Digest) -> Result<Composition> {
    let (status, parent, envelope, assessment, passed) = db
        .query_row(
            "SELECT c.status,c.parent,c.envelope,a.metrics,a.passed
        FROM compositions c LEFT JOIN assessments a USING(hash) WHERE c.hash=?",
            [hash.to_string()],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<bool>>(4)?,
                ))
            },
        )
        .map_err(sql_error)?;
    let mut value: Option<Value> = assessment.map(|s| decode(&s)).transpose()?;
    if let Some(v) = value.as_mut() {
        v["passed"] = json!(passed.unwrap_or(false));
    }
    Ok(Composition {
        hash,
        status,
        parent: parent.map(|s| s.parse()).transpose()?,
        envelope: decode(&envelope)?,
        assessment: value,
    })
}

fn manifest(envelope: &kvalah_security::VerifiedEnvelope) -> Result<Value> {
    if envelope.kind() != &EnvelopeKind::Manifest {
        return Err(error(
            ErrorCode::BadSignature,
            "signed composition manifest required",
        ));
    }
    let body: Value = serde_json::from_slice(envelope.canonical_payload())
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid signed composition"))?;
    if body["kind"] != "composition" {
        return Err(error(
            ErrorCode::ForbiddenScope,
            "manifest is outside composition scope",
        ));
    }
    Ok(body)
}

fn verified(c: &Composition, key: &PublicIdentity) -> Result<Value> {
    let signed = verify_envelope(&canonical(&c.envelope, LIMIT)?, key)?;
    let m = manifest(&signed)?;
    if sha256(signed.canonical_payload()) != c.hash || m["parent"] != json!(c.parent) {
        return Err(error(
            ErrorCode::HashMismatch,
            "stored composition identity changed",
        ));
    }
    Ok(m)
}

fn encode(value: &impl Serialize) -> Result<String> {
    String::from_utf8(canonical(value, LIMIT)?)
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid composition JSON"))
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &str) -> Result<T> {
    serde_json::from_str(bytes).map_err(|_| {
        error(
            ErrorCode::HashMismatch,
            "stored composition JSON is invalid",
        )
    })
}

fn read_value<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T> {
    serde_json::from_value(value.clone())
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid composition contract"))
}
