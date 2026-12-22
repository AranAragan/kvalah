use base64::{Engine as _, engine::general_purpose::STANDARD};
use kvalah_coordinator::peer::{PeerReader, Registration, StoragePeer};
use kvalah_coordinator::{
    Clock, Coordinator, EvaluationRequest, ExperimentPlan, LabIdentity, RoundStage,
    TrainingRequest, system_clock,
};
use kvalah_core::{
    AssignmentId, DeviceId, ErrorCode, ExperimentId, KvalahError, Result, Sha256Digest,
};
use kvalah_protocol::hash::sha256;
use kvalah_scheduler::RoundContract;
use kvalah_security::{PublicIdentity, SyntheticSecretStore};
use kvalah_storage::{Backend, Profile, StreamStore};
use kvalah_transport::{
    CancellationToken, Limits,
    server::LocalServer,
    traffic::{Pacing, TrafficController},
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env,
    fs::File,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    net::TcpListener,
};
use zeroize::Zeroizing;

const MAX_LINE: u64 = 12 << 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Startup {
    port: u16,
    project: String,
    signer: String,
    cert: String,
    key: String,
    fixed_time: Option<u64>,
    #[serde(default)]
    adjustable_time: bool,
    replica: Option<Replica>,
    network: Option<PrivateLan>,
    loopback_rate_bps: Option<u64>,
    #[serde(default)]
    loopback_fixed_rate: bool,
    bind_ip: Option<Ipv4Addr>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateLan {
    bind: Ipv4Addr,
    sources: Vec<Ipv4Addr>,
    data_path_bps: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Replica {
    id: String,
    authority: String,
    consent: bool,
    quota: u64,
    checkpoint: Value,
    bytes: Option<String>,
    source_file: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchPart {
    peer: Registration,
    grant: Value,
    authority: String,
    task: kvalah_core::AssignmentId,
    device: DeviceId,
    fixture_pkcs8: String,
    layout: kvalah_storage::StreamLayout,
    index: usize,
    budget: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceivePeer {
    peer: Registration,
    grant: Value,
    authority: String,
    task: kvalah_core::AssignmentId,
    device: DeviceId,
    fixture_pkcs8: String,
    layout: kvalah_storage::StreamLayout,
    budget: u64,
    deadline_s: u16,
    source_ip: Option<Ipv4Addr>,
}

async fn receive_peer(r: ReceivePeer, staging: &Path) -> Result<()> {
    if !(1..=7200).contains(&r.deadline_s) || r.budget < r.layout.bytes {
        return Err(error(
            ErrorCode::InvalidSchema,
            "invalid private transfer budget",
        ));
    }
    let keys =
        SyntheticSecretStore::from_pkcs8_b64(r.device.clone(), &Zeroizing::new(r.fixture_pkcs8))?;
    let peer = PeerReader::open_from(
        r.peer,
        r.grant,
        PublicIdentity::from_spki_b64(&r.authority)?,
        r.task,
        r.device,
        r.layout.clone(),
        r.source_ip,
    )?;
    let traffic = std::cell::Cell::new(r.budget);
    let store = Arc::new(StreamStore::open_staging(staging, r.layout.bytes)?);
    let stop = CancellationToken::new();
    let cancel = stop.clone();
    let deadline = Duration::from_secs(u64::from(r.deadline_s));
    let timer = tokio::spawn(async move {
        tokio::time::sleep(deadline).await;
        cancel.cancel();
    });
    let fetch = |index, _| {
        let (peer, keys, traffic, stop) = (&peer, &keys, &traffic, &stop);
        async move {
            println!("{}", json!({"requesting":index}));
            peer.part(index, keys, system_clock()().try_into()?, stop, |bytes| {
                let remaining = traffic
                    .get()
                    .checked_sub(bytes)
                    .ok_or_else(|| error(ErrorCode::TrafficCap, "peer transfer cap reached"))?;
                traffic.set(remaining);
                Ok(())
            })
            .await
        }
    };
    let hash = r.layout.sha256;
    let received = store
        .receive_async_profiled::<KvalahError, _, _>(r.layout, || 1, fetch)
        .await;
    timer.abort();
    let (receipt, _, disk) = received?;
    println!(
        "{}",
        json!({"status":"PASS","sha256":hash,"receipt":receipt,"disk":disk})
    );
    Ok(())
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    StoragePublish {
        file: PathBuf,
        chunk_bytes: u64,
    },
    StoragePublishPlanned {
        file: PathBuf,
        window: kvalah_storage::delivery::Window,
        goodput_bytes_s: Option<u64>,
        overhead_ms: u64,
    },
    StorageEnqueue {
        device: DeviceId,
        artifact: Sha256Digest,
        layout: Sha256Digest,
        window: kvalah_storage::delivery::Window,
    },
    StorageStatus {
        id: AssignmentId,
    },
    StorageCancel {
        id: AssignmentId,
    },
    StorageObservations,
    StorageObservationPage {
        epoch: Option<String>,
        after: u64,
        limit: usize,
    },
    StorageTraffic {
        decision_after: Option<u64>,
        decision_epoch: Option<String>,
        decision_limit: Option<usize>,
    },
    ReadPeer {
        request: Box<FetchPart>,
    },
    Pair {
        alias: Option<String>,
    },
    Approve {
        device: DeviceId,
    },
    Revoke {
        device: DeviceId,
    },
    Drain {
        device: DeviceId,
        on: bool,
    },
    Device {
        device: DeviceId,
    },
    Import {
        kind: String,
        content: String,
    },
    Preview {
        contract: RoundContract,
    },
    Create {
        plan: Box<ExperimentPlan>,
    },
    Continue {
        plan: Box<ExperimentPlan>,
    },
    Start {
        id: ExperimentId,
    },
    Pause {
        id: ExperimentId,
        on: bool,
    },
    Status {
        id: ExperimentId,
    },
    Cancel {
        id: ExperimentId,
    },
    Retry {
        id: ExperimentId,
    },
    Finish {
        id: ExperimentId,
    },
    Aggregate {
        id: ExperimentId,
    },
    EnableEvaluation,
    RegisterEvaluationDataset {
        manifest: Value,
        shards: Vec<(Sha256Digest, String)>,
    },
    RegisterEvaluationModel {
        variant: String,
        files_digest: Sha256Digest,
        provenance: String,
        manifest: Value,
    },
    StartEvaluation {
        request: EvaluationRequest,
    },
    EvaluationEvidence {
        id: String,
    },
    TrustEvaluationCalibration {
        id: Sha256Digest,
        trusted: bool,
    },
    ControlEvaluation {
        id: String,
        device: DeviceId,
        action: String,
    },
    EnableFusionTraining,
    #[cfg(feature = "local-cpu-validation")]
    ArmTrainingTransportFixture,
    #[cfg(feature = "local-cpu-validation")]
    TrainingTransportObservations,
    FusionTrainingPreview {
        request: TrainingRequest,
    },
    StartFusionTraining {
        request: TrainingRequest,
        approved: Sha256Digest,
    },
    FinishFusionTraining {
        id: String,
        evaluation: String,
    },
    #[cfg(feature = "local-cpu-validation")]
    FinishCpuValidation {
        id: String,
        config: Box<kvalah_coordinator::CpuValidatorConfig>,
    },
    FusionTrainingEvidence {
        id: String,
    },
    TrustTrainingCalibration {
        id: Sha256Digest,
        trusted: bool,
    },
    Executor {
        id: ExperimentId,
        stage: RoundStage,
        checkpoint: Option<Sha256Digest>,
    },
    Clock {
        at: u64,
    },
    Tick,
    Shutdown,
}

fn error(code: ErrorCode, message: &'static str) -> KvalahError {
    KvalahError::new(code, message)
}

async fn next(input: &mut BufReader<tokio::io::Stdin>) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let mut buf = Zeroizing::new(Vec::new());
    let n = input
        .take(MAX_LINE + 1)
        .read_until(b'\n', &mut buf)
        .await
        .map_err(|_| error(ErrorCode::Unavailable, "local command stream closed"))?;
    if n as u64 > MAX_LINE {
        return Err(error(ErrorCode::TooLarge, "local command line is too long"));
    }
    Ok((n > 0).then_some(buf))
}

fn decode(input: &str) -> Result<Vec<u8>> {
    STANDARD
        .decode(input)
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid local base64"))
}

async fn command(
    app: &Coordinator,
    command: Command,
    clock: Option<&AtomicU64>,
    traffic: Option<&TrafficController>,
) -> Result<Value> {
    match command {
        Command::StoragePublish { file, chunk_bytes } => {
            if !file.is_absolute() || !file.is_file() {
                return Err(error(
                    ErrorCode::InvalidSchema,
                    "Storage needs an explicit local file",
                ));
            }
            let file = File::open(file)
                .map_err(|_| error(ErrorCode::NotFound, "Storage file unavailable"))?;
            app.publish_storage(file, chunk_bytes).await
        }
        Command::StoragePublishPlanned {
            file,
            window,
            goodput_bytes_s,
            overhead_ms,
        } => {
            if !file.is_absolute() || !file.is_file() {
                return Err(error(
                    ErrorCode::InvalidSchema,
                    "Storage needs an explicit local file",
                ));
            }
            let file = File::open(file)
                .map_err(|_| error(ErrorCode::NotFound, "Storage file unavailable"))?;
            app.publish_planned_storage(file, window, goodput_bytes_s, overhead_ms)
                .await
        }
        Command::StorageEnqueue {
            device,
            artifact,
            layout,
            window,
        } => app.enqueue_storage(device, artifact, layout, window).await,
        Command::StorageStatus { id } => app.storage_status(id).await,
        Command::StorageCancel { id } => app.cancel_storage(id).await,
        Command::StorageObservations => Ok(app.storage_observations()),
        Command::StorageObservationPage {
            epoch,
            after,
            limit,
        } => Ok(app.storage_observation_page(epoch.as_deref(), after, limit)),
        Command::StorageTraffic {
            decision_after,
            decision_epoch,
            decision_limit,
        } => {
            let snapshot = traffic.map(|controller| {
                let (rate, released, reason) = controller.observation();
                json!({"automatic":controller.is_automatic(),"rate_bytes_s":rate,
                    "released_bytes":released,"reason":reason})
            });
            let mut report = json!({"pacer":snapshot,"maximum_job_ms":kvalah_storage::delivery::MAX_JOB_MS,
                "maximum_bytes":kvalah_storage::delivery::MAX_BYTES});
            if let (Some(controller), Some(after)) = (traffic, decision_after) {
                report["decision_page"] = controller.decision_page(
                    decision_epoch.as_deref(),
                    after,
                    decision_limit.unwrap_or(128),
                );
            }
            Ok(report)
        }
        Command::ReadPeer { request } => {
            let r = *request;
            if url::Url::parse(&r.peer.endpoint)
                .ok()
                .is_none_or(|u| u.host() != Some(url::Host::Ipv4(Ipv4Addr::LOCALHOST)))
            {
                return Err(error(
                    ErrorCode::ForbiddenScope,
                    "fixture peer must be on loopback",
                ));
            }
            let keys = SyntheticSecretStore::from_pkcs8_b64(r.device.clone(), &r.fixture_pkcs8)?;
            let peer = PeerReader::open(
                r.peer,
                r.grant,
                PublicIdentity::from_spki_b64(&r.authority)?,
                r.task,
                r.device,
                r.layout,
            )?;
            let bytes = peer
                .part(
                    r.index,
                    &keys,
                    system_clock()().try_into()?,
                    &CancellationToken::new(),
                    |size| {
                        if size > r.budget {
                            Err(error(
                                ErrorCode::TrafficCap,
                                "fixture transfer budget exhausted",
                            ))
                        } else {
                            Ok(())
                        }
                    },
                )
                .await?;
            Ok(json!({"sha256":sha256(&bytes),"bytes":bytes.len()}))
        }
        Command::Pair { alias } => app.create_pairing(alias.as_deref()).await,
        Command::Approve { device } => app.approve_device(device).await,
        Command::Revoke { device } => app.revoke_device(device).await,
        Command::Drain { device, on } => app.drain_device(device, on).await,
        Command::Device { device } => app.device_report(device).await,
        Command::Import { kind, content } => app
            .import_artifact(decode(&content)?, &kind)
            .await
            .map(|a| json!(a)),
        Command::Preview { contract } => contract
            .preview()
            .map(|r| json!({"digest":r.digest(),"contract":r.contract()})),
        Command::Create { plan } => app.create_experiment(*plan).await,
        Command::Continue { plan } => app.continue_round(*plan).await,
        Command::Start { id } => app.start_experiment(id).await,
        Command::Pause { id, on } => app.pause_experiment(id, on).await,
        Command::Status { id } => app.experiment_status(id).await,
        Command::Cancel { id } => app.cancel_experiment(id).await,
        Command::Retry { id } => app.retry_round(id).await,
        Command::Finish { id } => app.finish_after_round(id).await,
        Command::Aggregate { id } => app.aggregate_compute(id).await,
        Command::EnableEvaluation => {
            app.enable_fusion_evaluation().await?;
            Ok(json!({"evaluation_enabled":true}))
        }
        Command::RegisterEvaluationDataset { manifest, shards } => {
            if shards.is_empty() || shards.len() > 64 {
                return Err(error(
                    ErrorCode::InvalidSchema,
                    "invalid laboratory dataset shard count",
                ));
            }
            let count = shards.len();
            let artifacts = shards
                .into_iter()
                .map(|(hash, data)| Ok((*hash.as_bytes(), decode(&data)?)))
                .collect::<Result<std::collections::BTreeMap<_, _>>>()?;
            if artifacts.len() != count {
                return Err(error(
                    ErrorCode::InvalidSchema,
                    "duplicate laboratory dataset shard",
                ));
            }
            app.desktop_register_dataset(manifest, artifacts).await
        }
        Command::RegisterEvaluationModel {
            variant,
            files_digest,
            provenance,
            manifest,
        } => {
            app.desktop_register_variant(
                "ministral3b-ffa-r8-v1".into(),
                variant,
                files_digest,
                provenance,
                manifest,
            )
            .await
        }
        Command::StartEvaluation { request } => app.start_evaluation(request).await,
        Command::EvaluationEvidence { id } => app.evaluation_evidence(id).await,
        Command::TrustEvaluationCalibration { id, trusted } => {
            app.trust_evaluation_calibration(id, trusted).await
        }
        Command::ControlEvaluation { id, device, action } => {
            app.control_evaluation(id, device, action).await
        }
        Command::EnableFusionTraining => {
            app.enable_fusion_training().await?;
            Ok(json!({"fusion_training_enabled":true}))
        }
        #[cfg(feature = "local-cpu-validation")]
        Command::ArmTrainingTransportFixture => {
            app.arm_training_transport_fixture();
            Ok(json!({"armed":true}))
        }
        #[cfg(feature = "local-cpu-validation")]
        Command::TrainingTransportObservations => Ok(app.training_transport_observations()),
        Command::FusionTrainingPreview { request } => app.fusion_training_preview(request).await,
        Command::StartFusionTraining { request, approved } => {
            app.start_fusion_training(request, approved).await
        }
        #[cfg(feature = "local-cpu-validation")]
        Command::FinishCpuValidation { id, config } => app.finish_cpu_validation(id, *config).await,
        Command::FinishFusionTraining { id, evaluation } => {
            app.finish_fusion_training(id, evaluation).await
        }
        Command::FusionTrainingEvidence { id } => app.training_round_evidence(id).await,
        Command::TrustTrainingCalibration { id, trusted } => {
            app.trust_training_calibration(id, trusted).await
        }
        Command::Executor {
            id,
            stage,
            checkpoint,
        } => app.advance_test_executor(id, stage, checkpoint).await,
        Command::Clock { at } => {
            let clock = clock.ok_or_else(|| {
                error(
                    ErrorCode::ForbiddenScope,
                    "this laboratory uses the system clock",
                )
            })?;
            if at > kvalah_core::MAX_SAFE_INTEGER {
                return Err(error(ErrorCode::InvalidSchema, "invalid test clock"));
            }
            clock.store(at, Ordering::Release);
            Ok(json!({"time":at}))
        }
        Command::Tick => {
            app.tick().await?;
            Ok(json!({"ok":true}))
        }
        Command::Shutdown => Ok(json!({"ok":true})),
    }
}

async fn run() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let mode = args.next().ok_or_else(|| {
        error(
            ErrorCode::InvalidSchema,
            "expected new/open and laboratory path",
        )
    })?;
    let root = args
        .next()
        .ok_or_else(|| error(ErrorCode::InvalidSchema, "expected laboratory path"))?;
    if args.next().is_some() {
        return Err(error(
            ErrorCode::InvalidSchema,
            "unexpected command arguments",
        ));
    }
    let mut input = BufReader::new(tokio::io::stdin());
    let first = next(&mut input)
        .await?
        .ok_or_else(|| error(ErrorCode::InvalidSchema, "no laboratory startup record"))?;
    if mode == "receive-peer" {
        let request = serde_json::from_slice(&first).map_err(|_| {
            error(
                ErrorCode::InvalidSchema,
                "invalid private receiver configuration",
            )
        })?;
        return receive_peer(request, Path::new(&root)).await;
    }
    let startup: Startup = serde_json::from_slice(&first).map_err(|_| {
        error(
            ErrorCode::InvalidSchema,
            "invalid laboratory startup record",
        )
    })?;
    drop(first);
    let signer = Zeroizing::new(startup.signer);
    let key = Zeroizing::new(startup.key);
    let tie = LabIdentity::from_pkcs8(startup.project, &signer)?;
    let cert = decode(&startup.cert)?;
    let fp = sha256(&cert)
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    if startup.network.is_some() && startup.replica.is_none() {
        return Err(error(
            ErrorCode::ForbiddenScope,
            "private LAN listener is replica-only",
        ));
    }
    let bind = startup
        .network
        .as_ref()
        .map_or(startup.bind_ip.unwrap_or(Ipv4Addr::LOCALHOST), |net| {
            net.bind
        });
    let listener = TcpListener::bind((bind, startup.port))
        .await
        .map_err(|_| error(ErrorCode::Unavailable, "laboratory listener unavailable"))?;
    let cert = CertificateDer::from(cert);
    let key = PrivatePkcs8KeyDer::from(decode(&key)?).into();
    let limits = Limits {
        max_headers: 40,
        read: Duration::from_secs(60),
        response: Duration::from_secs(10),
        ..Limits::default()
    };
    let server = match startup.network {
        Some(net) => LocalServer::new_private_lan(listener, cert, key, limits, net.sources)
            .and_then(|server| {
                TrafficController::new(net.data_path_bps, Pacing::Adaptive)
                    .map(|traffic| server.with_traffic(traffic))
            }),
        None if bind.is_private() => {
            LocalServer::new_private_coordinator(listener, cert, key, limits)
        }
        None => LocalServer::new(listener, cert, key, limits),
    }
    .map_err(|_| error(ErrorCode::Unauthorized, "invalid laboratory TLS identity"))?;
    let server = if let Some(rate) = startup.loopback_rate_bps {
        if !bind.is_loopback() {
            return Err(error(
                ErrorCode::ForbiddenScope,
                "fixture rate requires loopback",
            ));
        }
        let pacing = if startup.loopback_fixed_rate {
            Pacing::Fixed
        } else {
            Pacing::Adaptive
        };
        let traffic = TrafficController::new(rate, pacing)
            .map_err(|_| error(ErrorCode::InvalidSchema, "invalid fixture rate"))?;
        server.with_traffic(traffic)
    } else {
        server
    }
    // Retire the idle socket before the legacy Worker's 10-second heartbeat.
    .with_header_timeout(Duration::from_secs(8))
    .map_err(|_| {
        error(
            ErrorCode::InvalidSchema,
            "invalid laboratory header timeout",
        )
    })?;
    let endpoint = server
        .address()
        .map_err(|_| error(ErrorCode::Unavailable, "unknown laboratory endpoint"))?;
    let isolated = if mode == "new" {
        Profile::create(Path::new(&root), Backend::Rust)?
    } else if mode == "open" {
        Profile::open(Path::new(&root))?
    } else {
        return Err(error(ErrorCode::InvalidSchema, "expected new/open"));
    };
    let adjustable = startup.adjustable_time;
    let injected = startup
        .fixed_time
        .or(adjustable.then_some(0))
        .map(|t| Arc::new(AtomicU64::new(t)));
    let clock: Clock = if let Some(clock) = injected.clone() {
        let wall = system_clock();
        Arc::new(move || {
            let at = clock.load(Ordering::Acquire);
            if adjustable && at == 0 { wall() } else { at }
        })
    } else {
        system_clock()
    };
    if let Some(r) = startup.replica {
        let (digest, source): (Sha256Digest, Box<dyn std::io::Read + Send>) =
            match (r.bytes, r.source_file) {
                (Some(bytes), None) => {
                    let bytes = decode(&bytes)?;
                    (sha256(&bytes), Box::new(std::io::Cursor::new(bytes)))
                }
                (None, Some(file)) => {
                    let digest = r.checkpoint["manifest"]["artifact"]["sha256"]
                        .as_str()
                        .ok_or_else(|| error(ErrorCode::InvalidSchema, "replica digest missing"))?
                        .parse()?;
                    let source = File::open(file)
                        .map_err(|_| error(ErrorCode::NotFound, "replica source unavailable"))?;
                    (digest, Box::new(source))
                }
                _ => {
                    return Err(error(
                        ErrorCode::InvalidSchema,
                        "expected a single replica source",
                    ));
                }
            };
        let registration = Registration {
            id: r.id,
            endpoint: format!("https://{endpoint}"),
            fingerprint: fp.clone(),
            artifacts: vec![digest],
            layout_digests: Default::default(),
        };
        let peer = StoragePeer::open(
            isolated,
            registration,
            PublicIdentity::from_spki_b64(&r.authority)?,
            r.consent,
            r.quota,
            clock,
        )
        .await?;
        peer.replicate(&r.checkpoint, source).await?;
        let registration = peer.registration(format!("https://{endpoint}")).await?;
        let stop = CancellationToken::new();
        let service = tokio::spawn(peer.serve(server, stop.clone()));
        println!(
            "{}",
            json!({"ready":true,"endpoint":format!("https://{endpoint}"),"fingerprint":fp,"replica":registration})
        );
        while let Some(line) = next(&mut input).await? {
            if matches!(
                serde_json::from_slice::<Command>(&line),
                Ok(Command::Shutdown)
            ) {
                println!("{}", json!({"data":{"ok":true}}));
                break;
            }
            println!(
                "{}",
                json!({"error":"FORBIDDEN_SCOPE","message":"storage-only laboratory peer"})
            );
        }
        stop.cancel();
        service
            .await
            .map_err(|_| error(ErrorCode::Unavailable, "storage listener stopped"))?
            .map_err(|_| error(ErrorCode::Unavailable, "storage listener failed"))?;
        return Ok(());
    }
    let app = Coordinator::open(isolated, tie, clock).await?;
    let traffic = server.traffic().cloned();
    let stop = CancellationToken::new();
    let service = tokio::spawn(app.clone().serve(server, stop.clone()));
    println!(
        "{}",
        json!({"ready":true,"endpoint":format!("https://{endpoint}"),"fingerprint":fp})
    );
    while let Some(line) = next(&mut input).await? {
        let parsed = serde_json::from_slice::<Command>(&line)
            .map_err(|_| error(ErrorCode::InvalidSchema, "invalid local command"));
        let shutting = matches!(parsed, Ok(Command::Shutdown));
        let reply = match parsed {
            Ok(action) => command(&app, action, injected.as_deref(), traffic.as_ref()).await,
            Err(e) => Err(e),
        };
        println!(
            "{}",
            match reply {
                Ok(data) => json!({"data":data}),
                Err(e) => json!({"error":e.code,"message":e.message}),
            }
        );
        if shutting {
            break;
        }
    }
    app.stop();
    stop.cancel();
    service
        .await
        .map_err(|_| error(ErrorCode::Unavailable, "listener task stopped"))?
        .map_err(|_| error(ErrorCode::Unavailable, "listener stopped"))?;
    Ok(())
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("{}: {}", e.code.name(), e.message);
        std::process::exit(1);
    }
}
