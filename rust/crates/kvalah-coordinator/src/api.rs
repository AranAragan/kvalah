use super::*;
use crate::enrollment::{Device, PairComplete as PairProof};
use bytes::Bytes;
use http::{Method, Request, Response, Uri, header};
use kvalah_core::{DeviceId, Sha256Digest};
use kvalah_protocol::signing::coordinator_request_target;
use kvalah_security::Kc2Headers;
use kvalah_transport::{
    CancellationToken,
    server::{Ingress, LocalServer, ServerCapacity, TransferSource},
    traffic::{LinkObservation, LinkPayload, LinkTiming},
};
use serde_json::json;
use std::{
    io,
    sync::OnceLock,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Route<'a> {
    Live,
    Ready,
    PairStart,
    PairComplete,
    DeviceState,
    ProfileBoundary,
    Session,
    Heartbeat,
    LinkSample,
    Claim,
    Task(&'a str, &'static str),
    Artifact(&'a str),
    Declare,
    Status(&'a str),
    Commit(&'a str),
    Content(&'a str),
    TransferBegin(&'a str),
    TransferComplete(&'a str),
    Part(&'a str, u64),
    EvaluationClaim,
    Evaluation(&'a str, &'static str),
    EvaluationPart(&'a str, &'a str),
    TrainingClaim,
    TrainingCalibration,
    Training(&'a str, &'static str),
    TrainingPart(&'a str, &'a str),
    TrainingUploadPart(&'a str, usize),
    FusionGrant,
    FusionGrantPart(&'a str, &'a str),
    FusionGrantResult(&'a str),
    StorageClaim,
    StorageJob(&'a str, &'static str),
    StoragePart(&'a str, usize),
    Unknown,
}

#[cfg(feature = "local-cpu-validation")]
#[derive(Default, serde::Serialize)]
pub(super) struct TrainingTransportFixture {
    downloads: Vec<(String, usize)>,
    uploads: Vec<(usize, usize)>,
    renew_failure: bool,
    renewals_after_failure: u64,
    releases: u64,
    lost_upload_ack: bool,
}

#[cfg(feature = "local-cpu-validation")]
impl Coordinator {
    /// Arm one bounded diagnostic series in a disposable CPU laboratory profile.
    pub fn arm_training_transport_fixture(&self) {
        *self.training_transport_fixture.lock().unwrap() =
            Some(TrainingTransportFixture::default());
    }

    pub fn training_transport_observations(&self) -> Value {
        json!(*self.training_transport_fixture.lock().unwrap())
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        })
}

pub fn route<'a>(method: &Method, path: &'a str) -> Route<'a> {
    use Route::*;
    match (method, path) {
        (&Method::GET, "/v2/health/live") => Live,
        (&Method::GET, "/v2/health/ready") => Ready,
        (&Method::POST, "/v2/pair/start") => PairStart,
        (&Method::POST, "/v2/pair/complete") => PairComplete,
        (&Method::GET, "/v2/devices/state") => DeviceState,
        (&Method::POST, "/v2/devices/session") => Session,
        (&Method::POST, "/v2/devices/profile-boundary") => ProfileBoundary,
        (&Method::POST, "/v2/devices/heartbeat") => Heartbeat,
        (&Method::POST, "/v2/devices/link-sample") => LinkSample,
        (&Method::POST, "/v2/tasks/claim") => Claim,
        (&Method::POST, "/v2/updates") => Declare,
        (&Method::POST, "/v2/fusion/evaluation/claim") => EvaluationClaim,
        (&Method::POST, "/v2/fusion/work/claim") => TrainingClaim,
        (&Method::POST, "/v2/fusion/work/calibration") => TrainingCalibration,
        (&Method::GET, "/v2/fusion/assignment") => FusionGrant,
        (&Method::POST, "/v2/storage/claim") => StorageClaim,
        _ => {
            let components = path.split('/').take(9).collect::<Vec<_>>();
            match (method, &components[..]) {
                (&Method::GET, ["", "v2", "artifacts", digest]) if hex_width(digest, 64) => {
                    Artifact(digest)
                }
                (&Method::POST, ["", "v2", "tasks", id, action]) if valid_id(id) => match *action {
                    "renew" => Task(id, "renew"),
                    "progress" => Task(id, "progress"),
                    "abandon" => Task(id, "abandon"),
                    _ => Unknown,
                },
                (&Method::POST, ["", "v2", "updates", id, "transfer", "begin"]) if valid_id(id) => {
                    TransferBegin(id)
                }
                (&Method::POST, ["", "v2", "updates", id, "transfer", "complete"])
                    if valid_id(id) =>
                {
                    TransferComplete(id)
                }
                (&Method::PUT, ["", "v2", "updates", id, "content"]) if valid_id(id) => Content(id),
                (&Method::PUT, ["", "v2", "updates", id, "parts", index])
                    if valid_id(id) && index.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    index.parse().ok().map_or(Unknown, |n| Part(id, n))
                }
                (&Method::GET, ["", "v2", "updates", id, "status"]) if valid_id(id) => Status(id),
                (&Method::POST, ["", "v2", "updates", id, "commit"]) if valid_id(id) => Commit(id),
                (&Method::POST, ["", "v2", "fusion", "evaluation", id, action]) if uuid(id) => {
                    match *action {
                        "renew" => Evaluation(id, "renew"),
                        "release" => Evaluation(id, "release"),
                        "receipt" => Evaluation(id, "receipt"),
                        _ => Unknown,
                    }
                }
                (&Method::GET, ["", "v2", "fusion", "evaluation", id, "status"]) if uuid(id) => {
                    Evaluation(id, "status")
                }
                (&Method::GET, ["", "v2", "fusion", "evaluation", id, "parts", digest])
                    if uuid(id) && hex_width(digest, 64) =>
                {
                    EvaluationPart(id, digest)
                }
                (&Method::POST, ["", "v2", "fusion", "work", id, action]) if uuid(id) => {
                    match *action {
                        "renew" => Training(id, "renew"),
                        "release" => Training(id, "release"),
                        _ => Unknown,
                    }
                }
                (&Method::POST, ["", "v2", "fusion", "work", id, "upload", action]) if uuid(id) => {
                    match *action {
                        "begin" => Training(id, "begin"),
                        "complete" => Training(id, "complete"),
                        _ => Unknown,
                    }
                }
                (&Method::GET, ["", "v2", "fusion", "work", id, "status"]) if uuid(id) => {
                    Training(id, "status")
                }
                (&Method::GET, ["", "v2", "fusion", "work", id, "parts", digest])
                    if uuid(id) && hex_width(digest, 64) =>
                {
                    TrainingPart(id, digest)
                }
                (&Method::PUT, ["", "v2", "fusion", "work", id, "upload", "parts", index])
                    if uuid(id) && index.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    index
                        .parse()
                        .ok()
                        .map_or(Unknown, |index| TrainingUploadPart(id, index))
                }
                (&Method::GET, ["", "v2", "fusion", "parts", id, digest])
                    if uuid(id) && hex_width(digest, 64) =>
                {
                    FusionGrantPart(id, digest)
                }
                (&Method::PUT, ["", "v2", "fusion", "results", id]) if uuid(id) => {
                    FusionGrantResult(id)
                }
                (&Method::POST, ["", "v2", "storage", id, action]) if uuid(id) => match *action {
                    "renew" => StorageJob(id, "renew"),
                    "complete" => StorageJob(id, "complete"),
                    _ => Unknown,
                },
                (&Method::GET, ["", "v2", "storage", id, "parts", index])
                    if uuid(id)
                        && !index.is_empty()
                        && index.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    index
                        .parse()
                        .ok()
                        .map_or(Unknown, |index| StoragePart(id, index))
                }
                _ => Unknown,
            }
        }
    }
}

impl Route<'_> {
    fn ingress(self) -> Ingress {
        let body_limit = match self {
            Self::LinkSample => 1024,
            Self::StoragePart(_, _) => 0,
            Self::Content(_) => MAX_UPDATE,
            Self::Part(_, _) | Self::TrainingUploadPart(_, _) => 4 * 1024 * 1024,
            Self::Training(_, "begin") => 256 * 1024,
            _ => MAX_JSON,
        };
        Ingress {
            body_limit,
            transfer: matches!(
                self,
                Self::Content(_)
                    | Self::Part(_, _)
                    | Self::Artifact(_)
                    | Self::TransferComplete(_)
                    | Self::EvaluationPart(_, _)
                    | Self::TrainingPart(_, _)
                    | Self::TrainingUploadPart(_, _)
                    | Self::Training(_, "complete")
                    | Self::FusionGrantPart(_, _)
                    | Self::FusionGrantResult(_)
                    | Self::StoragePart(_, _)
            ),
            require_length: true,
            managed_upload: matches!(self, Self::TrainingUploadPart(_, _)),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Bucket {
    credit: u64,
    last: u64,
}

impl Coordinator {
    pub async fn serve(
        self: Arc<Self>,
        server: LocalServer,
        stop: CancellationToken,
    ) -> io::Result<()> {
        let traffic = server.traffic().cloned();
        self.storage_delivery.bind(
            kvalah_core::Sha256Digest::from_bytes(server.certificate_digest()),
            traffic
                .as_ref()
                .map(kvalah_transport::traffic::TrafficController::ceiling_bytes_s),
        );
        self.automatic_transport.store(
            traffic
                .as_ref()
                .is_some_and(kvalah_transport::traffic::TrafficController::is_automatic),
            Ordering::Release,
        );
        let sync = self.clone();
        let work_stop = stop.clone();
        let maintenance = tokio::spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_secs(1));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _=work_stop.cancelled()=>break,
                    _=timer.tick()=>match async {
                        sync.tick().await?;
                        sync.tick_desktop_smoke().await?;
                        sync.tick_evaluation().await?;
                        sync.tick_fusion_training().await
                    }.await {
                        Ok(())=>sync.degraded.store(false,Ordering::Release),
                        Err(e) if e.code==ErrorCode::RateLimited=>(),
                        Err(_)=>sync.degraded.store(true,Ordering::Release),
                    }
                }
            }
        });
        let app = self.clone();
        let result = server
            .serve_bounded(
                ServerCapacity {
                    connections: 64,
                    requests: 32,
                    transfers: 16,
                },
                |method, uri| {
                    let target = target(uri).unwrap_or_default();
                    route(method, path(&target)).ingress()
                },
                move |request| {
                    let app = app.clone();
                    let traffic = traffic.clone();
                    async move { app.handle_profiled(request, traffic.as_ref()).await }
                },
                stop.clone(),
            )
            .await;
        self.stop();
        stop.cancel();
        let _ = maintenance.await;
        result
    }

    pub async fn handle(&self, request: Request<Bytes>) -> Response<Bytes> {
        self.handle_profiled(request, None).await
    }

    async fn handle_profiled(
        &self,
        request: Request<Bytes>,
        traffic: Option<&kvalah_transport::traffic::TrafficController>,
    ) -> Response<Bytes> {
        let correlation = hex_id::<6>("").unwrap_or_else(|_| "coordinator".into());
        let trace = profile_control().then(Instant::now);
        let result = self.dispatch(request, &correlation, traffic).await;
        if let Some(at) = trace {
            eprintln!(
                "{}",
                json!({"control_dispatch_us":at.elapsed().as_micros()})
            );
        }
        match result {
            Ok(reply) => reply,
            Err(e) => {
                let http = e.code.http_status();
                let value = json!({"error":{"code":e.code,"message":e.message,"correlation_id":correlation}});
                let mut response = json_reply(if http == 204 { 200 } else { http }, &value);
                if e.code == ErrorCode::RateLimited {
                    response
                        .headers_mut()
                        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
                }
                response
            }
        }
    }

    async fn dispatch(
        &self,
        request: Request<Bytes>,
        correlation: &str,
        traffic: Option<&kvalah_transport::traffic::TrafficController>,
    ) -> Result<Response<Bytes>> {
        use Route::*;
        let started = Instant::now();
        let target = target(request.uri())?;
        let path = path(&target);
        if !path.starts_with("/v2/") {
            return Err(err(ErrorCode::NotFound, "not found"));
        }
        let route = route(request.method(), path);
        if route == Live {
            let mut features = vec!["chunked-update-v1"];
            if self.storage_delivery.bound() {
                features.push(kvalah_storage::delivery::FEATURE);
            }
            if traffic.is_some() {
                features.push("adaptive-traffic-v1");
            }
            if traffic.is_some_and(kvalah_transport::traffic::TrafficController::is_automatic) {
                features.push("adaptive-traffic-v2");
            }
            if self.evaluation_enabled.load(Ordering::Acquire) {
                features.push("fusion-evaluation-v1");
            }
            if self.training_enabled.load(Ordering::Acquire) {
                features.extend([
                    "fusion-work-v2",
                    "fusion-unified-memory-v1",
                    "fusion-paced-upload-v1",
                    "fusion-paced-upload-small-parts-v1",
                ]);
            }
            return Ok(json_reply(
                200,
                &json!({"ok":true,"server_time":self.now(),"protocol_version":"2.0","features":features}),
            ));
        }
        if route == Ready {
            let ready = self.ready();
            return Ok(json_reply(
                if ready { 200 } else { 503 },
                &json!({"ready":ready}),
            ));
        }
        if !self.ready() {
            return Err(err(ErrorCode::Unavailable, "Coordinator is stopping"));
        }
        if request.body().len() > route.ingress().body_limit {
            return Err(err(ErrorCode::TooLarge, "body exceeds route limit"));
        }
        if request.headers().contains_key(header::TRANSFER_ENCODING) {
            return Err(err(
                ErrorCode::InvalidSchema,
                "chunked bodies are not accepted",
            ));
        }
        let body = || parse_body(request.body());
        if route == PairStart {
            return self.pair_start().map(|v| json_reply(200, &v));
        }
        if route == PairComplete {
            let input: PairProof = serde_json::from_value(body()?)
                .map_err(|_| err(ErrorCode::InvalidSchema, "invalid pairing proof"))?;
            return self.pair_complete(input).await.map(|v| json_reply(200, &v));
        }
        let (device, stamp) = self.authenticate(&request, &target).await?;
        let destination = route
            .ingress()
            .transfer
            .then(|| TransferSource(device.as_str().to_owned()));
        let query = || target.split_once('?').map(|(_, q)| q).unwrap_or_default();
        let param = |name: &str| {
            url::form_urlencoded::parse(query().as_bytes())
                .find_map(|(key, value)| (key == name).then(|| value.into_owned()))
        };
        let session = || param("session_id");
        let result = match route {
            DeviceState => {
                self.read(move |tx| Ok(json!({"state":Device::get(tx,&device,true)?.state})))
                    .await?
            }
            ProfileBoundary => self.profile_boundary(device, body()?).await?,
            Session => self.new_session(device).await?,
            Heartbeat => {
                let heartbeat = body()?;
                let reply = self
                    .heartbeat(device.clone(), heartbeat.clone(), stamp)
                    .await?;
                let link = &heartbeat["metrics"]["network_link"];
                if reply["state"] == "active"
                    && self.now().abs_diff(stamp) <= 20_000
                    && let Some(pacer) = traffic
                    && link["rtt_samples"]
                        .as_u64()
                        .is_some_and(|n| (5..=64).contains(&n))
                    && let (Some(median), Some(tail)) =
                        (link["rtt_p50_ms"].as_u64(), link["rtt_p95_ms"].as_u64())
                {
                    pacer.observe_tail_from(
                        device.as_str(),
                        Duration::from_millis(median),
                        Duration::from_millis(tail),
                    );
                }
                reply
            }
            LinkSample => {
                let input = body()?;
                let pacer = traffic.cloned();
                let clock = self.clock.clone();
                let queued = Instant::now();
                let dispatch_ms = queued.duration_since(started).as_millis() as u64;
                // Session rotation and this check run on the same Store actor.
                // Publish only while the authenticated session is still current.
                self.read(move |tx| {
                    let queue_ms = queued.elapsed().as_millis() as u64;
                    let enrolled = Device::get(tx, &device, false)?;
                    let session = enrolled.check_session(input["session_id"].as_str())?;
                    if let Some(pacer) = pacer
                        && let (Some(ms), Some(bytes), Some(rtt)) = (
                            input["interval_ms"].as_u64(),
                            input["payload_bytes"].as_u64(),
                            input["control_rtt_ms"].as_u64(),
                        )
                    {
                        let age = (i128::from(clock()) - i128::from(stamp))
                            .clamp(i128::from(i64::MIN), i128::from(i64::MAX))
                            as i64;
                        let payload = input["received_payload_total"].as_u64().map_or(
                            LinkPayload::Delta(bytes),
                            |total| LinkPayload::Cumulative {
                                total,
                                interval_bytes: bytes,
                            },
                        );
                        let measured_age = input["control_age_ms"]
                            .as_u64()
                            .unwrap_or(ms.saturating_sub(rtt));
                        let uncertainty = input["clock_uncertainty_ms"].as_u64();
                        pacer.observe_link(LinkObservation {
                            source: device.as_str(),
                            session,
                            signed_at_ms: stamp,
                            measurement_age: Duration::from_millis(
                                age.unsigned_abs()
                                    .saturating_add(measured_age)
                                    .saturating_add(uncertainty.unwrap_or_default()),
                            ),
                            rtt: Duration::from_millis(rtt),
                            interval: Duration::from_millis(ms),
                            payload,
                            timing: LinkTiming {
                                signed_timestamp_delta_ms: age,
                                worker_control_age_ms: measured_age,
                                worker_clock_sample_age_ms: input["clock_sample_age_ms"].as_u64(),
                                worker_clock_uncertainty_ms: uncertainty,
                                coordinator_queue_ms: queue_ms,
                                coordinator_dispatch_ms: dispatch_ms,
                            },
                        });
                    }
                    Ok(())
                })
                .await?;
                json!({"ok":true,"server_time":self.now()})
            }
            Claim => self.claim(device, body()?).await?,
            EvaluationClaim => self.evaluation_claim(device, body()?).await?,
            Evaluation(id, "status") => {
                self.evaluation_status(device, id.into(), session()).await?
            }
            Evaluation(id, "renew") => {
                let mut reply = self.evaluation_renew(device, id.into(), body()?).await?;
                reply["correlation_id"] = json!(correlation);
                reply
            }
            Evaluation(id, "release") => {
                self.evaluation_release(device, id.into(), body()?).await?
            }
            Evaluation(id, "receipt") => {
                self.evaluation_receipt(device, id.into(), body()?).await?
            }
            EvaluationPart(id, hash) => {
                let bytes = self
                    .evaluation_part(device, id.into(), hash.parse()?, session())
                    .await?;
                return Ok(Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::CONTENT_LENGTH, bytes.len())
                    .header(header::CACHE_CONTROL, "no-store")
                    .extension(destination.expect("evaluation part transfer"))
                    .body(Bytes::from(bytes))
                    .expect("fixed binary response"));
            }
            TrainingClaim => self.fusion_training_claim(device, body()?).await?,
            TrainingCalibration => self.fusion_training_calibration(device, body()?).await?,
            Training(id, "status") => self.fusion_training_status(device, id.into()).await?,
            Training(id, "renew") => {
                let renew = body()?;
                #[cfg(feature = "local-cpu-validation")]
                if renew["phase"] == "DOWNLOADING"
                    && let Some(trace) = self.training_transport_fixture.lock().unwrap().as_mut()
                    && trace.downloads.len() >= 2
                    && !trace.renew_failure
                {
                    trace.renew_failure = true;
                    return Err(err(
                        ErrorCode::Unavailable,
                        "laboratory transient download renewal",
                    ));
                }
                #[cfg(feature = "local-cpu-validation")]
                let downloading = renew["phase"] == "DOWNLOADING";
                let mut reply = self.fusion_training_renew(device, id.into(), renew).await?;
                #[cfg(feature = "local-cpu-validation")]
                if downloading
                    && let Some(trace) = self.training_transport_fixture.lock().unwrap().as_mut()
                    && trace.renew_failure
                {
                    trace.renewals_after_failure += 1;
                }
                reply["correlation_id"] = json!(correlation);
                reply
            }
            Training(id, "release") => {
                let released = self
                    .fusion_training_release(device, id.into(), body()?)
                    .await?;
                #[cfg(feature = "local-cpu-validation")]
                if let Some(trace) = self.training_transport_fixture.lock().unwrap().as_mut() {
                    trace.releases += 1;
                }
                released
            }
            Training(id, "begin") => self.fusion_upload_begin(device, id.into(), body()?).await?,
            Training(id, "complete") => {
                self.fusion_upload_complete(device, id.into(), body()?, request.body().clone())
                    .await?
            }
            TrainingUploadPart(id, index) => {
                let hash = param("sha256")
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| err(ErrorCode::ChunkRetry, "training chunk digest mismatch"))?;
                let stored = self
                    .fusion_upload_part(
                        device,
                        id.into(),
                        index,
                        hash,
                        request.body().to_vec(),
                        request
                            .headers()
                            .get("x-kc-request-id")
                            .and_then(|value| value.to_str().ok())
                            .filter(|value| uuid(value)),
                    )
                    .await?;
                #[cfg(feature = "local-cpu-validation")]
                if let Some(trace) = self.training_transport_fixture.lock().unwrap().as_mut() {
                    if trace.uploads.len() < 128 {
                        trace.uploads.push((index, request.body().len()));
                    }
                    if !trace.lost_upload_ack {
                        trace.lost_upload_ack = true;
                        return Err(err(
                            ErrorCode::Unavailable,
                            "laboratory loss of durable part acknowledgement",
                        ));
                    }
                }
                stored
            }
            TrainingPart(id, hash) => {
                let bytes = self
                    .fusion_training_part(device, id.into(), hash.parse()?)
                    .await?;
                #[cfg(feature = "local-cpu-validation")]
                if let Some(trace) = self.training_transport_fixture.lock().unwrap().as_mut()
                    && trace.downloads.len() < 128
                {
                    trace.downloads.push((hash.to_owned(), bytes.len()));
                }
                return Ok(Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::CONTENT_LENGTH, bytes.len())
                    .header(header::CACHE_CONTROL, "no-store")
                    .extension(destination.expect("training part transfer"))
                    .body(Bytes::from(bytes))
                    .expect("fixed training part response"));
            }
            Task(id, action) => self.task_action(device, id.into(), action, body()?).await?,
            Artifact(hash) => {
                let bytes = self
                    .worker_artifact(device, hash.parse::<Sha256Digest>()?)
                    .await?;
                return Ok(Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::CONTENT_LENGTH, bytes.len())
                    .header("x-kc-sha256", hash)
                    .extension(destination.expect("artifact transfer"))
                    .body(Bytes::from(bytes))
                    .expect("fixed binary response"));
            }
            StorageClaim => self.claim_storage(device, body()?).await?,
            StorageJob(id, "renew") => self.renew_storage(device, id.parse()?, body()?).await?,
            StorageJob(id, "complete") => self.finish_storage(device, id.parse()?, body()?).await?,
            StoragePart(id, index) => {
                let mut reply = self
                    .read_storage_part(device, id.parse()?, index, request.headers())
                    .await?;
                reply
                    .extensions_mut()
                    .insert(destination.expect("Storage part transfer"));
                return Ok(reply);
            }
            FusionGrant => self.legacy_fusion_assignment(device).await?,
            FusionGrantPart(id, hash) => {
                let bytes = self
                    .legacy_fusion_part(device, id.into(), hash.parse()?)
                    .await?;
                return Ok(Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::CONTENT_LENGTH, bytes.len())
                    .header(header::CACHE_CONTROL, "no-store")
                    .extension(destination.expect("Fusion part transfer"))
                    .body(Bytes::from(bytes))
                    .expect("fixed grant part response"));
            }
            FusionGrantResult(id) => {
                let digest = param("sha256")
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| err(ErrorCode::InvalidSchema, "missing grant result hash"))?;
                let tokens = param("tokens")
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| {
                        err(ErrorCode::InvalidSchema, "missing grant result token count")
                    })?;
                self.legacy_fusion_result(
                    device,
                    id.into(),
                    digest,
                    tokens,
                    request.body().to_vec(),
                )
                .await?
            }
            Declare => self.declare_update(device, body()?).await?,
            Status(id) => self.update_status(device, id.into()).await?,
            Commit(id) => self.commit_update(device, id.into(), body()?).await?,
            Content(id) => {
                self.put_content(device, id.into(), session(), request.body().to_vec())
                    .await?
            }
            TransferBegin(id) => self.begin_transfer(device, id.into(), body()?).await?,
            TransferComplete(id) => self.finish_transfer(device, id.into(), body()?).await?,
            Part(id, index) => {
                let hash = param("sha256")
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| err(ErrorCode::ChunkRetry, "chunk digest mismatch"))?;
                self.put_part(
                    device,
                    id.into(),
                    session(),
                    index,
                    hash,
                    request.body().to_vec(),
                )
                .await?
            }
            _ => return Err(err(ErrorCode::NotFound, "not found")),
        };
        let mut reply = json_reply(200, &result);
        if let Some(destination) = destination {
            reply.extensions_mut().insert(destination);
        }
        if let Some(retry) = result["retry_after_s"].as_u64() {
            reply
                .headers_mut()
                .insert(header::RETRY_AFTER, header::HeaderValue::from(retry));
        }
        Ok(reply)
    }

    async fn authenticate(
        &self,
        request: &Request<Bytes>,
        target: &str,
    ) -> Result<(DeviceId, u64)> {
        let get = |name: &str| request.headers().get(name).and_then(|v| v.to_str().ok());
        let id: DeviceId = get("x-kc-device")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| err(ErrorCode::Unauthorized, "signed request required"))?
            .parse()?;
        if get("x-kc-sig").is_none_or(str::is_empty) {
            return Err(err(ErrorCode::Unauthorized, "signed request required"));
        }
        let now = self.now();
        let stamp = get("x-kc-ts")
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|s| now.abs_diff(*s) <= 120_000)
            .ok_or_else(|| {
                err(
                    ErrorCode::ClockSkew,
                    "request timestamp outside the allowed window",
                )
            })?;
        let lookup = id.clone();
        let auth = profile_control().then(Instant::now);
        let public = self
            .read(move |tx| Ok(Device::get(tx, &lookup, true)?.key))
            .await?;
        let lookup_us = auth.map(|at| at.elapsed().as_micros());
        let signature = auth.map(|_| Instant::now());
        let headers = request
            .headers()
            .iter()
            .map(|(name, value)| {
                value
                    .to_str()
                    .map(|v| (name.as_str(), v))
                    .map_err(|_| err(ErrorCode::BadSignature, "invalid request headers"))
            })
            .collect::<Result<Vec<_>>>()?;
        let claims = Kc2Headers::parse(&headers)?;
        let proof = claims
            .request(request.method().as_str(), target, request.body())
            .signing_bytes()?;
        PublicIdentity::from_spki_b64(&public)?.verify(&proof, claims.signature)?;
        let signature_us = signature.map(|at| at.elapsed().as_micros());
        let replay = auth.map(|_| Instant::now());
        let clock = self.clock.clone();
        self.replay
            .claim_ordered(claims.nonce, &id, move || {
                let now = clock();
                if now.abs_diff(stamp) > 120_000 {
                    return Err(err(ErrorCode::ClockSkew, "request timestamp expired"));
                }
                now.try_into()
            })?
            .resolve()
            .await?;
        let replay_us = replay.map(|at| at.elapsed().as_micros());
        self.rate(&id)?;
        if let Some(at) = auth {
            eprintln!(
                "{}",
                json!({"control_identity_lookup_us":lookup_us,
                "control_signature_us":signature_us,"control_replay_us":replay_us,
                "control_auth_us":at.elapsed().as_micros()})
            );
        }
        Ok((id, stamp))
    }

    fn rate(&self, id: &DeviceId) -> Result<()> {
        const BURST: u64 = 40_000;
        const REFILL: u64 = 20;
        let at = self.now();
        let mut limits = self
            .limits
            .lock()
            .map_err(|_| err(ErrorCode::Unavailable, "rate control unavailable"))?;
        if limits.len() >= 8192 && !limits.contains_key(id.as_str()) {
            limits.retain(|_, entry| at.saturating_sub(entry.last) < 60_000);
            if limits.len() >= 8192 {
                return Err(err(ErrorCode::RateLimited, "device rate table at capacity"));
            }
        }
        let b = limits.entry(id.as_str().to_owned()).or_insert(Bucket {
            credit: BURST,
            last: at,
        });
        b.credit = b
            .credit
            .saturating_add(at.saturating_sub(b.last).saturating_mul(REFILL))
            .min(BURST);
        b.last = at.max(b.last);
        if b.credit < 1000 {
            return Err(err(ErrorCode::RateLimited, "slow down"));
        }
        b.credit -= 1000;
        Ok(())
    }
}

fn profile_control() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("KVALAH_LAB_PROFILE_PHASES").is_some())
}

fn target(uri: &Uri) -> Result<String> {
    coordinator_request_target(uri.path_and_query().map_or("/", |value| value.as_str()))
}
fn path(target: &str) -> &str {
    target.split_once('?').map_or(target, |(path, _)| path)
}

pub(crate) fn parse_body(body: &[u8]) -> Result<Value> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| err(ErrorCode::InvalidSchema, "body must be a JSON object"))?;
    if !value.is_object() {
        return Err(err(ErrorCode::InvalidSchema, "body must be a JSON object"));
    }
    Ok(value)
}

fn json_reply(status: u16, body: &Value) -> Response<Bytes> {
    let bytes = Bytes::from(body.to_string());
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, bytes.len())
        .header(header::CACHE_CONTROL, "no-store")
        .body(bytes)
        .expect("fixed JSON response")
}
