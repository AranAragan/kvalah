use base64::{Engine, engine::general_purpose::STANDARD};
use kvalah_core::{DeviceId, ErrorCode, Sha256Digest, Timestamp};
use kvalah_protocol::hash::sha256;
use kvalah_security::{Kc2Request, PublicIdentity, SecretStore};
use kvalah_transport::{
    CancellationToken, Channel, Client, Diagnostic, Limits, Method, Request, RequestBody, Timings,
    TransportError, adaptive::DataTransfer, signed_request,
};
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use url::{Host, Url};

mod clock;
use clock::Clock;
use tokio::time::Instant;

pub(crate) type WireResult<T> = Result<T, TransportError>;
pub type Keys = Arc<dyn SecretStore + Send + Sync>;

pub(crate) fn invalid() -> TransportError {
    TransportError::new(Diagnostic::Unknown, "INVALID_SCHEMA")
}

pub(crate) fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn random<const N: usize>() -> WireResult<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)
        .map_err(|_| TransportError::new(Diagnostic::Unavailable, ErrorCode::Unavailable.name()))?;
    Ok(bytes)
}

fn coordinator_origin(origin: &str) -> WireResult<bool> {
    let parsed = Url::parse(origin).map_err(|_| invalid())?;
    if parsed.scheme() != "https" {
        return Err(invalid());
    }
    match parsed.host() {
        Some(Host::Ipv4(ip)) if ip.is_loopback() => Ok(false),
        Some(Host::Ipv6(ip)) if ip.is_loopback() => Ok(false),
        Some(Host::Ipv4(ip)) if ip.is_private() => Ok(true),
        _ => Err(TransportError::new(Diagnostic::Unknown, "FORBIDDEN_SCOPE")),
    }
}

struct Invitation {
    origin: String,
    pin: String,
    code: String,
}

impl Invitation {
    fn parse(input: &str) -> WireResult<Self> {
        if input.len() > 4096 {
            return Err(invalid());
        }
        let url = Url::parse(input.trim()).map_err(|_| invalid())?;
        if url.scheme() != "kvalah-compute"
            || url.host_str() != Some("pair")
            || !url.path().is_empty()
            || url.port().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(invalid());
        }
        let mut fields = [None, None, None];
        for (key, value) in url.query_pairs() {
            let slot = match key.as_ref() {
                "e" => &mut fields[0],
                "fp" => &mut fields[1],
                "c" => &mut fields[2],
                _ => return Err(invalid()),
            };
            if slot.replace(value.into_owned()).is_some() {
                return Err(invalid());
            }
        }
        let [Some(origin), Some(pin), Some(code)] = fields else {
            return Err(invalid());
        };
        coordinator_origin(&origin)?;
        let code: String = code
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_uppercase())
            .collect();
        if code.len() != 10 {
            return Err(invalid());
        }
        Ok(Self { origin, pin, code })
    }
}

#[cfg(feature = "fuzzing")]
pub fn validate_lab_pairing(input: &str) -> WireResult<()> {
    Invitation::parse(input).map(|_| ())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Enrollment {
    pub origin: String,
    pub pin: String,
    pub device: DeviceId,
    pub key_digest: Sha256Digest,
    pub project: String,
    pub coordinator_key: String,
}

/// Prove that the current pinned authority recognizes this exact key and
/// has no unreconciled assignment. This never acquires a Worker session.
pub async fn verify_profile_boundary(
    link: &Enrollment,
    keys: Keys,
    plan: Sha256Digest,
    stop: &CancellationToken,
) -> WireResult<Value> {
    let remote = Remote::enrolled(link, keys, None)?;
    remote.synchronize(stop).await?;
    let challenge = Sha256Digest::from_bytes(random::<32>()?);
    let reply = remote
        .post(
            "/v2/devices/profile-boundary",
            json!({
                "challenge":challenge, "plan":plan
            }),
            stop,
        )
        .await;
    let now = remote.now();
    remote.close();
    let reply = reply?;
    let record = &reply["record"];
    let invalid_proof =
        || TransportError::new(Diagnostic::InvalidSignature, "PROFILE_BOUNDARY_INVALID");
    let key = PublicIdentity::from_spki_b64(&link.coordinator_key).map_err(|_| invalid_proof())?;
    let bytes = serde_json::to_vec(&record).map_err(|_| invalid_proof())?;
    let canonical = kvalah_protocol::canonical::canonical_json(&bytes, Default::default())
        .map_err(|_| invalid_proof())?;
    key.verify(
        &canonical,
        reply["signature"].as_str().ok_or_else(invalid_proof)?,
    )
    .map_err(|_| invalid_proof())?;
    if record["format"] != "kvalah-compute-profile-boundary/1"
        || record["device"].as_str() != Some(link.device.as_str())
        || record["project"] != link.project
        || record["coordinator_key"] != link.coordinator_key
        || record["key_digest"].as_str() != Some(&link.key_digest.to_string())
        || record["challenge"].as_str() != Some(&challenge.to_string())
        || record["plan"].as_str() != Some(&plan.to_string())
        || !record["observed_at"]
            .as_u64()
            .is_some_and(|at| now.abs_diff(at) <= 15_000)
    {
        return Err(invalid_proof());
    }
    if !record["blocked"].as_array().is_some_and(Vec::is_empty) {
        return Err(TransportError::new(
            Diagnostic::Unknown,
            "PROFILE_BOUNDARY_BUSY",
        ));
    }
    Ok(reply)
}

pub(crate) enum PairStage {
    Enrolled,
    Recover,
    New,
}

pub(crate) struct Remote {
    wire: Arc<Client>,
    pub data: Arc<DataTransfer>,
    keys: Keys,
    device: DeviceId,
    clock: Clock,
    pub chunked: AtomicBool,
    pub training: AtomicBool,
    paced_fusion_upload: AtomicBool,
    small_fusion_parts: AtomicBool,
    pub evaluation: AtomicBool,
    pub storage_delivery: AtomicBool,
    pub link_sampling: AtomicBool,
    pub link_sampling_v2: AtomicBool,
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
}

impl Remote {
    pub fn enrolled(
        link: &Enrollment,
        keys: Keys,
        bits_per_second: Option<u64>,
    ) -> WireResult<Self> {
        if keys.identity().digest() != link.key_digest {
            return Err(TransportError::new(
                Diagnostic::InvalidSignature,
                "BAD_SIGNATURE",
            ));
        }
        PublicIdentity::from_spki_b64(&link.coordinator_key)
            .map_err(|_| TransportError::new(Diagnostic::InvalidSignature, "BAD_SIGNATURE"))?;
        Self::new(
            &link.origin,
            &link.pin,
            link.device.clone(),
            keys,
            bits_per_second,
        )
    }

    fn new(
        origin: &str,
        pin: &str,
        device: DeviceId,
        keys: Keys,
        bits_per_second: Option<u64>,
    ) -> WireResult<Self> {
        let lan = coordinator_origin(origin)?;
        use kvalah_transport::traffic::{Pacing, TrafficController};
        let traffic = bits_per_second
            .map(|bits| TrafficController::new(bits, Pacing::Adaptive))
            .transpose()?
            .or_else(|| lan.then(TrafficController::automatic));
        Ok(Self {
            wire: Client::new_with_traffic(origin, pin, Limits::default(), traffic)?,
            data: Arc::new(DataTransfer::default()),
            keys,
            device,
            clock: Clock::default(),
            chunked: AtomicBool::new(false),
            training: AtomicBool::new(false),
            paced_fusion_upload: AtomicBool::new(false),
            small_fusion_parts: AtomicBool::new(false),
            evaluation: AtomicBool::new(false),
            storage_delivery: AtomicBool::new(false),
            link_sampling: AtomicBool::new(false),
            link_sampling_v2: AtomicBool::new(false),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
        })
    }

    pub fn now(&self) -> u64 {
        self.clock.now(Instant::now()).unwrap_or_else(wall_ms)
    }

    pub fn close(&self) {
        self.wire.close();
    }

    pub fn reset_path(&self) {
        self.wire.reset_path();
        self.data.reset_path();
        self.clock.reset();
    }

    pub fn receive_progress(&self) -> (bool, u64) {
        self.wire.receive_progress()
    }

    pub fn receive_body_progress(&self) -> (bool, u64) {
        self.wire.receive_body_progress()
    }

    pub fn preferred_upload_width(&self) -> Option<u64> {
        if self.small_fusion_parts.load(Ordering::Acquire) {
            self.wire.managed_upload_part_width()
        } else {
            self.wire
                .automatic_pacing()
                .then_some(kvalah_transport::traffic::AUTOMATIC_UPLOAD_PART_BYTES)
        }
    }

    pub fn check_upload_window(&self, bytes: usize, remaining: Duration) -> WireResult<()> {
        self.wire.check_upload_window(
            bytes,
            self.paced_fusion_upload.load(Ordering::Acquire),
            remaining,
        )
    }

    pub fn minimum_upload_duration(&self, bytes: usize) -> Duration {
        self.wire.minimum_upload_duration(bytes)
    }

    pub fn network_report(&self) -> Value {
        let data = self.data.observation();
        json!({
            "rtt_samples":data.rtt_samples,"rtt_p50_ms":data.rtt_p50_ms,
            "rtt_p95_ms":data.rtt_p95_ms,"rtt_p99_ms":data.rtt_p99_ms,"jitter_p95_ms":data.jitter_p95_ms,
            "rtt_history_oldest_age_ms":data.rtt_history_oldest_age_ms,
            "rtt_history_latest_age_ms":data.rtt_history_latest_age_ms,
            "goodput_bytes_s":data.goodput_bytes_s,"interrupted_requests":data.interrupted_requests,
            "retried_requests":data.retried_requests,"successful_parts":data.successful_parts,
            "last_recovery_ms":data.last_recovery_ms
        })
    }

    pub async fn synchronize(&self, stop: &CancellationToken) -> WireResult<()> {
        let sent = Instant::now();
        let reply = self
            .json(Method::GET, "/v2/health/live", None, false, stop)
            .await?;
        let server = reply["server_time"]
            .as_u64()
            .and_then(|v| Timestamp::try_from(v).ok())
            .ok_or_else(invalid)?;
        if reply["protocol_version"] != "2.0" || reply["ok"] != true {
            return Err(TransportError::new(
                Diagnostic::Unknown,
                "UNSUPPORTED_PROTOCOL",
            ));
        }
        self.clock.observe(server.get(), sent, Instant::now());
        self.link_sampling.store(
            reply["features"].as_array().is_some_and(|features| {
                features
                    .iter()
                    .any(|feature| feature == "adaptive-traffic-v1")
            }),
            Ordering::Release,
        );
        self.link_sampling_v2.store(
            reply["features"].as_array().is_some_and(|features| {
                features
                    .iter()
                    .any(|feature| feature == "adaptive-traffic-v2")
            }),
            Ordering::Release,
        );
        self.chunked.store(
            reply["features"]
                .as_array()
                .is_some_and(|f| f.iter().any(|feature| feature == "chunked-update-v1")),
            Ordering::Release,
        );
        self.evaluation.store(
            reply["features"]
                .as_array()
                .is_some_and(|features| features.iter().any(|f| f == "fusion-evaluation-v1")),
            Ordering::Release,
        );
        self.training.store(
            reply["features"]
                .as_array()
                .is_some_and(|v| v.iter().any(|f| f == "fusion-work-v2")),
            Ordering::Release,
        );
        self.paced_fusion_upload.store(
            reply["features"]
                .as_array()
                .is_some_and(|v| v.iter().any(|feature| feature == "fusion-paced-upload-v1")),
            Ordering::Release,
        );
        self.small_fusion_parts.store(
            reply["features"].as_array().is_some_and(|features| {
                features
                    .iter()
                    .any(|f| f == "fusion-paced-upload-small-parts-v1")
            }),
            Ordering::Release,
        );
        self.storage_delivery.store(
            reply["features"].as_array().is_some_and(|features| {
                features
                    .iter()
                    .any(|feature| feature == kvalah_storage::delivery::FEATURE)
            }),
            Ordering::Release,
        );
        Ok(())
    }

    pub async fn link_sample(
        &self,
        mut body: Value,
        stop: &CancellationToken,
    ) -> WireResult<Value> {
        if let Some((age, uncertainty)) = self.clock.quality() {
            body["clock_sample_age_ms"] = json!(age);
            body["clock_uncertainty_ms"] = json!(uncertainty);
        }
        let sent = Instant::now();
        let reply = self.post("/v2/devices/link-sample", body, stop).await?;
        if let Some(server) = reply["server_time"]
            .as_u64()
            .and_then(|ms| Timestamp::try_from(ms).ok())
        {
            self.clock.observe(server.get(), sent, Instant::now());
        }
        Ok(reply)
    }

    pub async fn post(
        &self,
        path: &str,
        body: Value,
        stop: &CancellationToken,
    ) -> WireResult<Value> {
        self.json(Method::POST, path, Some(body), true, stop).await
    }

    pub async fn get(&self, path: &str, stop: &CancellationToken) -> WireResult<Value> {
        self.json(Method::GET, path, None, true, stop).await
    }

    pub(super) fn part_request(&self, path: &str) -> WireResult<Request<RequestBody>> {
        self.signed(Method::GET, path, &[])
    }

    pub fn storage_part_request(
        &self,
        path: &str,
        grant: &str,
        request_id: Option<Sha256Digest>,
    ) -> WireResult<Request<RequestBody>> {
        let mut request = self.part_request(path)?;
        request
            .headers_mut()
            .insert("x-kc-storage-grant", grant.parse().map_err(|_| invalid())?);
        if let Some(id) = request_id {
            request.headers_mut().insert(
                "x-kc-request-id",
                id.to_string().parse().map_err(|_| invalid())?,
            );
        }
        Ok(request)
    }

    pub(super) async fn read_signed_part(
        &self,
        request: Request<RequestBody>,
        bytes: usize,
        read: Duration,
        stop: &CancellationToken,
    ) -> WireResult<(Vec<u8>, Timings)> {
        let mut output = Vec::with_capacity(bytes);
        let reply = self
            .wire
            .request_part(request, &mut output, stop, bytes, read)
            .await;
        self.bytes_in
            .fetch_add(output.len() as u64, Ordering::Relaxed);
        let reply = reply?;
        if reply.status != 200 || output.len() != bytes {
            return Err(TransportError::new(Diagnostic::Unknown, "HASH_MISMATCH"));
        }
        Ok((output, reply.timings))
    }

    pub fn sign_evaluation(&self, record: Value) -> kvalah_core::Result<Value> {
        use kvalah_core::KvalahError;
        let bytes = serde_json::to_vec(&record).map_err(|_| {
            KvalahError::new(ErrorCode::InvalidSchema, "invalid evaluation receipt")
        })?;
        let parsed = kvalah_security::WorkerRecord::parse(&bytes)?;
        Ok(json!({"record":record,"signature":self.keys.sign_record(&parsed)?}))
    }

    pub fn public_key(&self) -> &PublicIdentity {
        self.keys.identity()
    }

    pub fn sign_training(
        &self,
        assignment: &[u8],
        authority: &PublicIdentity,
        output: Sha256Digest,
        record: &Value,
    ) -> kvalah_core::Result<Value> {
        kvalah_fusion::training_evidence::sign_receipt(
            assignment,
            authority,
            self.keys.as_ref(),
            self.now().try_into()?,
            output,
            record,
        )
    }

    pub async fn download(
        &self,
        hash: Sha256Digest,
        stop: &CancellationToken,
    ) -> WireResult<Vec<u8>> {
        self.exchange(
            Method::GET,
            &format!("/v2/artifacts/{hash}"),
            &[],
            true,
            Channel::Data,
            stop,
        )
        .await
    }

    pub async fn upload(
        &self,
        target: &str,
        data: &[u8],
        stop: &CancellationToken,
    ) -> WireResult<Value> {
        decode_json(
            &self
                .exchange(Method::PUT, target, data, true, Channel::Data, stop)
                .await?,
        )
    }

    pub async fn upload_managed_part(
        &self,
        target: &str,
        data: &[u8],
        stop: &CancellationToken,
    ) -> WireResult<Value> {
        if !self.paced_fusion_upload.load(Ordering::Acquire) {
            return self.upload(target, data, stop).await;
        }
        let request = self.signed(Method::PUT, target, data)?;
        self.bytes_out
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        let mut reply = Vec::new();
        let result = self
            .wire
            .request_managed_upload(request, &mut reply, stop)
            .await;
        self.bytes_in
            .fetch_add(reply.len() as u64, Ordering::Relaxed);
        result?;
        decode_json(&reply)
    }

    async fn json(
        &self,
        method: Method,
        target: &str,
        body: Option<Value>,
        signed: bool,
        stop: &CancellationToken,
    ) -> WireResult<Value> {
        let mut bytes = Vec::new();
        if let Some(body) = body {
            bytes = serde_json::to_vec(&body).map_err(|_| invalid())?;
        }
        decode_json(
            &self
                .exchange(method, target, &bytes, signed, Channel::Control, stop)
                .await?,
        )
    }

    async fn exchange(
        &self,
        method: Method,
        target: &str,
        body: &[u8],
        signed: bool,
        channel: Channel,
        stop: &CancellationToken,
    ) -> WireResult<Vec<u8>> {
        let request = if signed {
            self.signed(method, target, body)?
        } else {
            Request::builder()
                .method(method)
                .uri(target)
                .body(RequestBody::bytes(body.to_vec()))
                .map_err(|_| invalid())?
        };
        // Count all offered bytes conservatively even if a partial send or ACK
        // is interrupted. The transfer path checks this ledger before sending.
        self.bytes_out
            .fetch_add(body.len() as u64, Ordering::Relaxed);
        let mut bytes = Vec::new();
        let result = self.wire.request(channel, request, &mut bytes, stop).await;
        self.bytes_in
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        result?;
        Ok(bytes)
    }

    fn signed(
        &self,
        method: Method,
        target: &str,
        body: &[u8],
    ) -> WireResult<Request<RequestBody>> {
        let nonce: String = random::<16>()?.iter().map(|b| format!("{b:02x}")).collect();
        let timestamp = Timestamp::try_from(self.now()).map_err(|_| invalid())?;
        signed_request(
            self.keys.as_ref(),
            &Kc2Request {
                method: method.as_str(),
                target,
                body,
                timestamp,
                nonce: &nonce,
                device: &self.device,
            },
        )
    }
}

fn decode_json(bytes: &[u8]) -> WireResult<Value> {
    if bytes.len() > 1024 * 1024 {
        return Err(TransportError::new(Diagnostic::Limit, "TOO_LARGE"));
    }
    serde_json::from_slice(bytes).map_err(|_| invalid())
}

pub(crate) async fn enroll(
    invitation: &str,
    device: DeviceId,
    keys: Keys,
    alias: &str,
    stop: &CancellationToken,
    stage: impl FnOnce(&Enrollment) -> WireResult<PairStage>,
) -> WireResult<Enrollment> {
    let Invitation { origin, pin, code } = Invitation::parse(invitation)?;
    if alias.trim().is_empty()
        || alias.len() > 160
        || !device.as_str().strip_prefix("dev-").is_some_and(|s| {
            s.len() == 32
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    {
        return Err(invalid());
    }
    let remote = Remote::new(&origin, &pin, device.clone(), keys.clone(), None)?;
    let attempt = async {
        let start = remote
            .json(Method::POST, "/v2/pair/start", Some(json!({})), false, stop)
            .await?;
        let challenge = start["challenge"]
            .as_str()
            .filter(|s| s.len() == 32)
            .ok_or_else(invalid)?;
        let project = start["project_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .ok_or_else(invalid)?;
        let coordinator_key = start["coordinator_key"].as_str().ok_or_else(invalid)?;
        PublicIdentity::from_spki_b64(coordinator_key).map_err(|_| invalid())?;
        let link = Enrollment {
            origin,
            pin,
            device,
            key_digest: keys.identity().digest(),
            project: project.into(),
            coordinator_key: coordinator_key.into(),
        };
        match stage(&link)? {
            PairStage::Enrolled => return Ok(link),
            PairStage::Recover => {
                // The remote commit can survive an interrupted local transaction.
                // The pinned server must recognize the same signed device first.
                match remote.post("/v2/devices/session", json!({}), stop).await {
                    Ok(response) => {
                        let session = kvalah_protocol::dto::DeviceSession::deserialize(&response)
                            .map_err(|_| invalid())?;
                        if session.state == kvalah_protocol::dto::Registration::Revoked {
                            return Err(invalid());
                        }
                        return Ok(link);
                    }
                    Err(error) if matches!(error.code.as_str(), "NOT_FOUND" | "UNAUTHORIZED") => (),
                    Err(error) => return Err(error),
                }
            }
            PairStage::New => (),
        }
        let public = keys.identity().spki_base64().map_err(|_| invalid())?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, sha256(code.as_bytes()).as_bytes());
        let code_mac =
            STANDARD.encode(hmac::sign(&key, format!("{challenge}|{public}").as_bytes()).as_ref());
        let signature = keys
            .sign_pairing(&link.device, challenge, &code_mac)
            .map_err(|e| TransportError::new(Diagnostic::InvalidSignature, e.code.name()))?;
        let done = remote.json(Method::POST, "/v2/pair/complete", Some(json!({
            "challenge":challenge,"device_id":link.device,"public_key":public,"alias":alias,
            "code_mac":code_mac,"signature":signature,"capabilities":null,"runtime_version":"0.4.0"
        })), false, stop).await?;
        if done["project_id"] != link.project
            || done["coordinator_key"] != link.coordinator_key
            || done["device_id"] != link.device.as_str()
            || done["state"] != "pending"
        {
            return Err(TransportError::new(
                Diagnostic::InvalidSignature,
                "BAD_SIGNATURE",
            ));
        }
        Ok(link)
    };
    let result = tokio::time::timeout(Duration::from_secs(50), attempt)
        .await
        .unwrap_or_else(|_| {
            Err(TransportError::new(
                Diagnostic::ResponseTimeout,
                "UNAVAILABLE",
            ))
        });
    remote.close();
    result
}
