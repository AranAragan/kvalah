//! Least-privilege Fusion checkpoint replica backed by the isolated storage actor.
use super::*;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http::{Method, Request, Response, header};
use kvalah_core::{AssignmentId, DeviceId, MAX_SAFE_INTEGER, Sha256Digest};
use kvalah_security::{EnvelopeKind, Kc2Headers, StorageScope, verify_envelope};
use kvalah_storage::{Artifact, StreamLayout, account_traffic};
use kvalah_transport::{
    CancellationToken,
    server::{Ingress, LocalServer, ServerCapacity},
};
use serde::Deserialize;
use serde_json::json;
use std::io::{self, Read};
use url::{Host, Url};

const BASE: &str = "/v2/fusion/storage";
const SKEW: u64 = 120_000;
const MAX_ENTRIES: u64 = 128;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    pub id: String,
    pub endpoint: String,
    pub fingerprint: String,
    pub artifacts: Vec<Sha256Digest>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub layout_digests: HashMap<Sha256Digest, Sha256Digest>,
}

pub fn layout_digest(layout: &StreamLayout) -> Result<Sha256Digest> {
    layout.digest()
}

fn name_ok(value: &str) -> bool {
    (1..=48).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn pin_ok(value: &str) -> bool {
    value.len() == 95
        && value.split(':').all(|p| {
            p.len() == 2
                && p.bytes()
                    .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
        })
}

impl Registration {
    pub fn validate(mut self) -> Result<Self> {
        let invalid = || {
            err(
                ErrorCode::InvalidSchema,
                "storage peer needs a pinned private IPv4 HTTPS endpoint",
            )
        };
        let target = Url::parse(&self.endpoint).map_err(|_| invalid())?;
        if !name_ok(&self.id)
            || !pin_ok(&self.fingerprint)
            || !matches!(target.host(),Some(Host::Ipv4(ip)) if ip.is_private()||ip.is_loopback())
            || target.scheme() != "https"
            || target.path() != "/"
            || target.query().is_some()
            || target.fragment().is_some()
            || !target.username().is_empty()
            || target.password().is_some()
            || self.artifacts.is_empty()
            || self.artifacts.len() as u64 > MAX_ENTRIES
            || self.layout_digests.len() as u64 > MAX_ENTRIES
            || self
                .layout_digests
                .keys()
                .any(|hash| !self.artifacts.contains(hash))
        {
            return Err(invalid());
        }
        self.endpoint = target.origin().ascii_serialization();
        let mut seen = std::collections::HashSet::new();
        self.artifacts.retain(|v| seen.insert(*v));
        Ok(self)
    }
}

pub struct StoragePeer {
    store: Storage,
    cas: Arc<ReadCas>,
    authority: PublicIdentity,
    clock: Clock,
    id: String,
    fingerprint: String,
    layout_digests: HashMap<Sha256Digest, Sha256Digest>,
    limit: u64,
}

impl StoragePeer {
    pub async fn open(
        profile: Profile,
        config: Registration,
        authority: PublicIdentity,
        consent: bool,
        limit: u64,
        clock: Clock,
    ) -> Result<Arc<Self>> {
        if !consent {
            return Err(err(
                ErrorCode::ConsentRequired,
                "checkpoint sharing requires local consent",
            ));
        }
        let config = config.validate()?;
        if !(1..=MAX_SAFE_INTEGER).contains(&limit) {
            return Err(err(
                ErrorCode::InvalidSchema,
                "invalid storage traffic quota",
            ));
        }
        let store = tokio::task::spawn_blocking(move || Storage::open(profile, "rust06-peer", 64))
            .await
            .map_err(|_| err(ErrorCode::Unavailable, "storage peer writer did not start"))??;
        let cas = store.fusion_weights()?.resolve().await?;
        let allowed = config.artifacts;
        store.transaction(Store::StoragePeer,move|tx|{
            tx.execute_batch("CREATE TABLE IF NOT EXISTS kvalah_storage_replica_scope_v1(hash TEXT PRIMARY KEY);
                CREATE TABLE IF NOT EXISTS kvalah_storage_replica_manifests_v1(hash TEXT PRIMARY KEY,envelope TEXT NOT NULL);
                CREATE TABLE IF NOT EXISTS kvalah_storage_peer_replay_v1(device TEXT NOT NULL,nonce TEXT NOT NULL,expires INTEGER NOT NULL,
                PRIMARY KEY(device,nonce));
                DELETE FROM kvalah_storage_replica_scope_v1;").map_err(sql_error)?;
            for hash in allowed{
                tx.execute("INSERT INTO kvalah_storage_replica_scope_v1 VALUES (?)",[hash.to_string()]).map_err(sql_error)?;
            }
            Ok(())
        })?.resolve().await?;
        Ok(Arc::new(Self {
            store,
            cas: Arc::new(cas),
            authority,
            clock,
            id: config.id,
            fingerprint: config.fingerprint,
            layout_digests: config.layout_digests,
            limit,
        }))
    }

    /// Replicate an operator-supplied file that matches the Coordinator's signed layout.
    pub async fn replicate(
        &self,
        envelope: &Value,
        bytes: impl Read + Send + 'static,
    ) -> Result<Sha256Digest> {
        let attachment = decode_checkpoint(&canonical(envelope)?, &self.authority)?;
        let digest = attachment.sha256;
        self.check_layout(&attachment, None)?;
        let allowed = self
            .store
            .read(Store::StoragePeer, move |db| in_scope(db, digest))?
            .resolve()
            .await?;
        if !allowed {
            return Err(err(
                ErrorCode::ForbiddenScope,
                "checkpoint is outside replica scope",
            ));
        }
        self.store
            .publish_fusion_weight(
                Artifact {
                    sha256: digest,
                    bytes: attachment.bytes,
                },
                bytes,
            )?
            .resolve()
            .await?;
        let value = record(envelope)?;
        self.store
            .transaction(Store::StoragePeer, move |db| {
                let prior: Option<String> = db
                    .query_row(
                        "SELECT envelope FROM kvalah_storage_replica_manifests_v1 WHERE hash=?",
                        [digest.to_string()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(sql_error)?;
                if let Some(prior) = prior {
                    if canonical(&decode::<Value>(&prior)?)?
                        != canonical(&decode::<Value>(&value)?)?
                    {
                        return Err(err(
                            ErrorCode::DuplicateDifferent,
                            "registered checkpoint layout differs",
                        ));
                    }
                } else {
                    db.execute(
                        "INSERT INTO kvalah_storage_replica_manifests_v1 VALUES (?,?)",
                        params![digest.to_string(), value],
                    )
                    .map_err(sql_error)?;
                }
                Ok(digest)
            })?
            .resolve()
            .await
    }

    /// Reconstruct a replica announcement from published, signed manifests.
    pub async fn registration(&self, endpoint: String) -> Result<Registration> {
        let persisted = self
            .store
            .read(Store::StoragePeer, |db| {
                let mut rows = db
                    .prepare(
                        "SELECT m.envelope FROM kvalah_storage_replica_manifests_v1 m
                JOIN kvalah_storage_replica_scope_v1 s ON m.hash=s.hash ORDER BY m.hash",
                    )
                    .map_err(sql_error)?;
                rows.query_map([], |row| row.get::<_, String>(0))
                    .map_err(sql_error)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(sql_error)
            })?
            .resolve()
            .await?;
        let mut artifacts = Vec::with_capacity(persisted.len());
        let mut layouts = HashMap::new();
        for envelope in persisted {
            let layout = decode_checkpoint(envelope.as_bytes(), &self.authority)?;
            artifacts.push(layout.sha256);
            layouts.insert(layout.sha256, layout.digest()?);
        }
        Registration {
            id: self.id.clone(),
            endpoint,
            fingerprint: self.fingerprint.clone(),
            artifacts,
            layout_digests: layouts,
        }
        .validate()
    }

    pub async fn serve(
        self: Arc<Self>,
        server: LocalServer,
        stop: CancellationToken,
    ) -> io::Result<()> {
        server
            .serve_bounded(
                ServerCapacity {
                    connections: 24,
                    requests: 12,
                    transfers: 8,
                },
                |_, _| Ingress {
                    body_limit: 0,
                    transfer: true,
                    require_length: true,
                    managed_upload: false,
                },
                move |request| {
                    let peer = self.clone();
                    async move { peer.handle(request).await }
                },
                stop,
            )
            .await
    }

    pub async fn handle(&self, request: Request<Bytes>) -> Response<Bytes> {
        match self.part(request).await {
            Ok(data) => Response::builder()
                .status(200)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::CONTENT_LENGTH, data.len())
                .header(header::CACHE_CONTROL, "no-store")
                .body(Bytes::from(data))
                .expect("fixed peer part response"),
            Err(error) => {
                let body = Bytes::from(
                    json!({"error":{"code":error.code,"message":error.message}}).to_string(),
                );
                Response::builder()
                    .status(error.code.http_status())
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_LENGTH, body.len())
                    .header(header::CACHE_CONTROL, "no-store")
                    .body(body)
                    .expect("fixed peer error response")
            }
        }
    }

    async fn part(&self, request: Request<Bytes>) -> Result<Vec<u8>> {
        let target = request.uri().path();
        let suffix = target
            .strip_prefix(BASE)
            .and_then(|s| s.strip_prefix('/'))
            .ok_or_else(|| err(ErrorCode::NotFound, "storage endpoint not found"))?;
        let (artifact, part) = suffix
            .split_once("/parts/")
            .ok_or_else(|| err(ErrorCode::NotFound, "storage endpoint not found"))?;
        if request.method() != Method::GET
            || !request.body().is_empty()
            || request.uri().query().is_some()
            || request.headers().contains_key(header::TRANSFER_ENCODING)
            || !hex_width(artifact, 64)
            || !hex_width(part, 64)
        {
            return Err(err(ErrorCode::NotFound, "storage endpoint not found"));
        }
        let hash: Sha256Digest = artifact.parse()?;
        let part: Sha256Digest = part.parse()?;
        let mut fields = request.headers().get_all("x-kc-fusion-grant").iter();
        let grant = fields
            .next()
            .and_then(|h| h.to_str().ok())
            .filter(|s| s.len() <= 4096);
        let grant = grant
            .filter(|_| fields.next().is_none())
            .ok_or_else(|| err(ErrorCode::Unauthorized, "storage grant required"))?;
        let raw = URL_SAFE_NO_PAD
            .decode(grant)
            .map_err(|_| err(ErrorCode::Unauthorized, "invalid storage grant encoding"))?;
        let signed = verify_envelope(&raw, &self.authority)?;
        let manifest: Value = serde_json::from_slice(signed.canonical_payload())
            .map_err(|_| err(ErrorCode::InvalidSchema, "invalid signed storage grant"))?;
        let headers = request
            .headers()
            .iter()
            .map(|(key, value)| {
                value
                    .to_str()
                    .map(|v| (key.as_str(), v))
                    .map_err(|_| err(ErrorCode::BadSignature, "invalid storage request header"))
            })
            .collect::<Result<Vec<_>>>()?;
        let claims = Kc2Headers::parse(&headers)?;
        let device = claims.request("GET", target, b"").device.clone();
        let key = PublicIdentity::from_spki_b64(
            manifest["device_key"]
                .as_str()
                .ok_or_else(|| err(ErrorCode::ForbiddenScope, "storage device key missing"))?,
        )?;
        let assignment: AssignmentId = manifest["task"]
            .as_str()
            .ok_or_else(|| err(ErrorCode::ForbiddenScope, "storage task identity missing"))?
            .parse()?;
        let scope = StorageScope {
            device: &device,
            device_key: &key,
            assignment: &assignment,
            artifact: hash,
            peer: &self.id,
            peer_fingerprint: &self.fingerprint,
        };
        let at = (self.clock)();
        signed.authorize_storage(&scope, at.try_into()?)?;
        let request_proof = claims.request("GET", target, b"");
        if claims.timestamp.get().abs_diff(at) > SKEW {
            return Err(err(
                ErrorCode::BadSignature,
                "storage signature timestamp expired",
            ));
        }
        key.verify(&request_proof.signing_bytes()?, claims.signature)?;
        let expires = manifest["expires"]
            .as_u64()
            .expect("validated grant lifetime");
        let granted_layout: Option<Sha256Digest> = manifest
            .get("layout_sha256")
            .map(|v| decode(&v.to_string()))
            .transpose()?;
        let nonce = claims.nonce.to_owned();
        let charge_key = sha256(format!("{device}:{nonce}").as_bytes());
        let clock = self.clock.clone();
        let stamp = claims.timestamp.get();
        let stored = self
            .store
            .transaction(Store::StoragePeer, move |tx| {
                let now = clock();
                if now >= expires || stamp.abs_diff(now) > SKEW {
                    return Err(err(ErrorCode::ForbiddenScope, "storage grant expired"));
                }
                if !in_scope(tx, hash)? {
                    return Err(err(ErrorCode::NotFound, "checkpoint is not replicated"));
                }
                tx.execute(
                    "DELETE FROM kvalah_storage_peer_replay_v1 WHERE expires<=?",
                    [now],
                )
                .map_err(sql_error)?;
                let used: u64 = tx
                    .query_row(
                        "SELECT count(*) FROM kvalah_storage_peer_replay_v1",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(sql_error)?;
                if used >= 8192 {
                    return Err(err(
                        ErrorCode::Unavailable,
                        "storage peer request queue is full",
                    ));
                }
                if tx
                    .execute(
                        "INSERT OR IGNORE INTO kvalah_storage_peer_replay_v1 VALUES (?,?,?)",
                        params![device.as_str(), nonce, expires.min(now + 2 * SKEW)],
                    )
                    .map_err(sql_error)?
                    != 1
                {
                    return Err(err(ErrorCode::Conflict, "storage request was replayed"));
                }
                tx.query_row(
                    "SELECT envelope FROM kvalah_storage_replica_manifests_v1 WHERE hash=?",
                    [hash.to_string()],
                    |r| r.get::<_, String>(0),
                )
                .map_err(sql_error)
            })?
            .resolve()
            .await?;
        let layout = decode_checkpoint(stored.as_bytes(), &self.authority)?;
        if layout.sha256 != hash {
            return Err(err(ErrorCode::HashMismatch, "replica layout was changed"));
        }
        self.check_layout(&layout, granted_layout)?;
        let index = layout
            .parts
            .iter()
            .position(|p| p.sha256 == part)
            .ok_or_else(|| {
                err(
                    ErrorCode::NotFound,
                    "checkpoint block is unavailable at this peer",
                )
            })?;
        let cas = self.cas.clone();
        let data = tokio::task::spawn_blocking(move || cas.read_part(&layout, index))
            .await
            .map_err(|_| err(ErrorCode::Unavailable, "storage replica reader stopped"))??;
        let size = data.len() as u64;
        let limit = self.limit;
        let clock = self.clock.clone();
        self.store
            .transaction(Store::StoragePeer, move |tx| {
                let at = clock();
                if at >= expires {
                    return Err(err(
                        ErrorCode::ForbiddenScope,
                        "storage authority expired before delivery",
                    ));
                }
                account_traffic(tx, charge_key, size, at.try_into()?, limit)?;
                Ok(())
            })?
            .resolve()
            .await?;
        Ok(data)
    }

    fn check_layout(&self, layout: &StreamLayout, granted: Option<Sha256Digest>) -> Result<()> {
        if let Some(expected) = self.layout_digests.get(&layout.sha256).copied().or(granted)
            && (granted.is_some_and(|digest| digest != expected)
                || layout_digest(layout)? != expected)
        {
            return Err(err(
                ErrorCode::ForbiddenScope,
                "storage grant and replica use different part layouts",
            ));
        }
        Ok(())
    }
}

fn in_scope(db: &Connection, hash: Sha256Digest) -> Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM kvalah_storage_replica_scope_v1 WHERE hash=?)",
        [hash.to_string()],
        |r| r.get(0),
    )
    .map_err(sql_error)
}

fn decode_checkpoint(raw: &[u8], authority: &PublicIdentity) -> Result<StreamLayout> {
    let signed = verify_envelope(raw, authority)?;
    let m: Value = serde_json::from_slice(signed.canonical_payload()).map_err(|_| {
        err(
            ErrorCode::InvalidSchema,
            "invalid storage checkpoint manifest",
        )
    })?;
    if signed.kind() != &EnvelopeKind::Manifest || m["kind"] != "storage-checkpoint" {
        return Err(err(
            ErrorCode::ForbiddenScope,
            "storage nodes accept only signed checkpoint manifests",
        ));
    }
    let layout: StreamLayout = serde_json::from_value(m["artifact"].clone())
        .map_err(|_| err(ErrorCode::InvalidSchema, "invalid storage layout"))?;
    layout.validate()?;
    Ok(layout)
}

/// A downloader pinned to a single registered replica, assignment, signer and checkpoint.
pub struct PeerReader {
    client: Arc<kvalah_transport::Client>,
    source: Registration,
    grant: Value,
    authority: PublicIdentity,
    task: AssignmentId,
    device: DeviceId,
    artifact: StreamLayout,
    layout_digest: Sha256Digest,
}

impl PeerReader {
    pub fn open(
        source: Registration,
        grant: Value,
        authority: PublicIdentity,
        task: AssignmentId,
        device: DeviceId,
        artifact: StreamLayout,
    ) -> Result<Self> {
        Self::open_from(source, grant, authority, task, device, artifact, None)
    }

    pub fn open_from(
        source: Registration,
        grant: Value,
        authority: PublicIdentity,
        task: AssignmentId,
        device: DeviceId,
        artifact: StreamLayout,
        bind: Option<std::net::Ipv4Addr>,
    ) -> Result<Self> {
        let layout_digest = layout_digest(&artifact)?;
        let source = source.validate()?;
        if !source.artifacts.contains(&artifact.sha256)
            || source
                .layout_digests
                .get(&artifact.sha256)
                .is_some_and(|digest| *digest != layout_digest)
        {
            return Err(err(
                ErrorCode::ForbiddenScope,
                "peer has no matching replica",
            ));
        }
        let limits = kvalah_transport::Limits {
            body_bytes: artifact.chunk_bytes as usize,
            ..Default::default()
        };
        let client = match bind {
            Some(ip) => kvalah_transport::Client::new_private_lan(
                &source.endpoint,
                &source.fingerprint,
                limits,
                ip,
            ),
            None => kvalah_transport::Client::new(&source.endpoint, &source.fingerprint, limits),
        }
        .map_err(|_| err(ErrorCode::InvalidSchema, "invalid pinned storage endpoint"))?;
        Ok(Self {
            client,
            source,
            grant,
            authority,
            task,
            device,
            artifact,
            layout_digest,
        })
    }

    pub async fn part(
        &self,
        index: usize,
        keys: &(impl kvalah_security::SecretStore + Sync),
        at: Timestamp,
        cancel: &CancellationToken,
        charge: impl FnOnce(u64) -> Result<()>,
    ) -> Result<Vec<u8>> {
        use kvalah_security::Kc2Request;
        let part = self
            .artifact
            .parts
            .get(index)
            .ok_or_else(|| err(ErrorCode::ForbiddenScope, "part outside replica"))?;
        let encoded = canonical(&self.grant)?;
        let proof = verify_envelope(&encoded, &self.authority)?;
        proof.authorize_storage(
            &StorageScope {
                device: &self.device,
                device_key: keys.identity(),
                assignment: &self.task,
                artifact: self.artifact.sha256,
                peer: &self.source.id,
                peer_fingerprint: &self.source.fingerprint,
            },
            at,
        )?;
        if self
            .grant
            .get("manifest")
            .and_then(|manifest| manifest.get("layout_sha256"))
            .is_some_and(|digest| digest != &json!(self.layout_digest))
        {
            return Err(err(
                ErrorCode::ForbiddenScope,
                "storage grant layout differs",
            ));
        }
        let expires = self.grant["manifest"]["expires"]
            .as_u64()
            .ok_or_else(|| err(ErrorCode::LeaseExpired, "storage grant has no lifetime"))?;
        if cancel.is_cancelled() {
            return Err(err(ErrorCode::Paused, "storage transfer cancelled"));
        }
        let nonce = hex_id::<16>("")?;
        let path = format!("{BASE}/{}/parts/{}", self.artifact.sha256, part.sha256);
        let mut request = kvalah_transport::signed_request(
            keys,
            &Kc2Request {
                method: "GET",
                target: &path,
                body: &[],
                timestamp: at,
                nonce: &nonce,
                device: &self.device,
            },
        )
        .map_err(|_| err(ErrorCode::BadSignature, "could not sign storage request"))?;
        request.headers_mut().insert(
            "x-kc-fusion-grant",
            URL_SAFE_NO_PAD
                .encode(encoded)
                .parse()
                .map_err(|_| err(ErrorCode::InvalidSchema, "invalid storage grant header"))?,
        );
        charge(part.bytes)?;
        let mut body = Vec::new();
        let reply = tokio::time::timeout(
            std::time::Duration::from_millis(expires.saturating_sub(at.get())),
            self.client.request_part(
                request,
                &mut body,
                cancel,
                part.bytes as usize,
                std::time::Duration::from_secs(15),
            ),
        )
        .await
        .map_err(|_| {
            err(
                ErrorCode::LeaseExpired,
                "storage authority expired during transfer",
            )
        })?
        .map_err(|e| match e.category {
            kvalah_transport::Diagnostic::PinMismatch => {
                err(ErrorCode::Unauthorized, "storage peer TLS pin changed")
            }
            kvalah_transport::Diagnostic::Cancelled => {
                err(ErrorCode::Paused, "storage transfer cancelled")
            }
            _ => KvalahError::new(
                e.code.parse().unwrap_or(ErrorCode::Unavailable),
                format!("storage transport {:?} at {:?}", e.category, e.phase),
            ),
        })?;
        if reply.status != 200 {
            return Err(err(
                ErrorCode::ChunkRetry,
                "unexpected storage transfer response",
            ));
        }
        if body.len() as u64 != part.bytes || sha256(&body) != part.sha256 {
            return Err(err(ErrorCode::ChunkRetry, "storage part digest differs"));
        }
        Ok(body)
    }
}

impl LabIdentity {
    pub fn sign_replica(&self, artifact: &StreamLayout) -> Result<Value> {
        artifact.validate()?;
        let manifest = json!({"format":"kvalah-expert-fusion/v1","kind":"storage-checkpoint","artifact":artifact});
        Ok(json!({"signature":self.sign(&manifest)?,"manifest":manifest}))
    }

    pub fn storage_sources(
        &self,
        peers: Vec<Registration>,
        assignment: &Value,
        worker: &DeviceId,
        key: &str,
        at: Timestamp,
    ) -> Result<Vec<Value>> {
        let public = PublicIdentity::from_spki_b64(&self.public)?;
        let signed = verify_envelope(&canonical(assignment)?, &public)?;
        let f: Value = serde_json::from_slice(signed.canonical_payload())
            .map_err(|_| err(ErrorCode::InvalidSchema, "invalid storage assignment"))?;
        let expiry = f["expires"]
            .as_u64()
            .filter(|n| *n > at.get())
            .ok_or_else(|| err(ErrorCode::LeaseExpired, "storage assignment expired"))?;
        let parent: Sha256Digest = f["parent"]
            .as_str()
            .ok_or_else(|| err(ErrorCode::InvalidSchema, "missing storage parent"))?
            .parse()?;
        let id: AssignmentId = f["id"]
            .as_str()
            .ok_or_else(|| err(ErrorCode::InvalidSchema, "missing storage assignment"))?
            .parse()?;
        let expert = f["artifacts"].as_array().and_then(|list| {
            list.iter()
                .find(|a| a["kind"] == "expert" && a["sha256"] == json!(parent))
        });
        if signed.kind() != &EnvelopeKind::Manifest
            || f["kind"] != "worker-task"
            || f["device"] != worker.as_str()
            || expert.is_none()
        {
            return Err(err(
                ErrorCode::ForbiddenScope,
                "storage grant would exceed the signed training assignment",
            ));
        }
        let expert = expert.expect("matched authorized expert");
        let expected_layout = if ["bytes", "chunk_bytes", "parts"]
            .into_iter()
            .any(|key| expert.get(key).is_some())
        {
            let layout: StreamLayout = decode(
                &json!({
                    "sha256":parent, "bytes":expert["bytes"],
                    "chunk_bytes":expert["chunk_bytes"], "parts":expert["parts"]
                })
                .to_string(),
            )?;
            Some(layout_digest(&layout)?)
        } else {
            None
        };
        PublicIdentity::from_spki_b64(key)?;
        let mut found = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for peer in peers {
            let p = peer.validate()?;
            if p.artifacts.contains(&parent)
                && expected_layout
                    .is_none_or(|digest| p.layout_digests.get(&parent) == Some(&digest))
                && seen.insert(p.id.clone())
            {
                let mut manifest = json!({"format":"kvalah-expert-fusion/v1","kind":"storage-read","device":worker,"device_key":key,
                    "task":id,"artifact":parent,"peer":p.id,"fingerprint":p.fingerprint,"expires":expiry.min(at.get()+SKEW)});
                if let Some(digest) = expected_layout {
                    manifest["layout_sha256"] = json!(digest);
                }
                let grant = json!({"signature":self.sign(&manifest)?,"manifest":manifest});
                found.push(json!({"id":p.id,"endpoint":p.endpoint,"fingerprint":p.fingerprint,"grant":grant}));
                if found.len() == 4 {
                    break;
                }
            }
        }
        Ok(found)
    }
}
