use base64::{Engine as _, engine::general_purpose::STANDARD};
use kvalah_coordinator::peer::{PeerReader, Registration, StoragePeer};
use kvalah_coordinator::{
    Clock, Coordinator, EvaluationRequest, ExperimentPlan, LabIdentity, RoundStage,
    TrainingRequest, system_clock,
};
use kvalah_core::{DeviceId, ErrorCode, ExperimentId, KvalahError, Result, Sha256Digest};
use kvalah_protocol::hash::sha256;
use kvalah_scheduler::RoundContract;
use kvalah_security::{PublicIdentity, SyntheticSecretStore};
use kvalah_storage::{Backend, Profile};
use kvalah_transport::{CancellationToken, Limits, server::LocalServer};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env,
    path::Path,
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
    replica: Option<Replica>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Replica {
    id: String,
    authority: String,
    consent: bool,
    quota: u64,
    checkpoint: Value,
    bytes: String,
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
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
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

async fn command(app: &Coordinator, command: Command, clock: Option<&AtomicU64>) -> Result<Value> {
    match command {
        Command::ReadPeer { request } => {
            let r = *request;
            if !url::Url::parse(&r.peer.endpoint)
                .ok()
                .is_some_and(|u| u.host() == Some(url::Host::Ipv4(std::net::Ipv4Addr::LOCALHOST)))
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
    let server = LocalServer::new(
        TcpListener::bind(("127.0.0.1", startup.port))
            .await
            .map_err(|_| error(ErrorCode::Unavailable, "loopback listener unavailable"))?,
        CertificateDer::from(cert),
        PrivatePkcs8KeyDer::from(decode(&key)?).into(),
        Limits {
            max_headers: 40,
            read: Duration::from_secs(60),
            response: Duration::from_secs(10),
            ..Limits::default()
        },
    )
    .map_err(|_| error(ErrorCode::Unauthorized, "invalid laboratory TLS identity"))?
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
    let injected = startup.fixed_time.map(|t| Arc::new(AtomicU64::new(t)));
    let clock: Clock = if let Some(clock) = injected.clone() {
        Arc::new(move || clock.load(Ordering::Acquire))
    } else {
        system_clock()
    };
    if let Some(r) = startup.replica {
        let bytes = decode(&r.bytes)?;
        let registration = Registration {
            id: r.id,
            endpoint: format!("https://{endpoint}"),
            fingerprint: fp.clone(),
            artifacts: vec![sha256(&bytes)],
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
        peer.replicate(&r.checkpoint, std::io::Cursor::new(bytes))
            .await?;
        let stop = CancellationToken::new();
        let service = tokio::spawn(peer.serve(server, stop.clone()));
        println!(
            "{}",
            json!({"ready":true,"endpoint":format!("https://{endpoint}"),"fingerprint":fp})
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
            Ok(action) => command(&app, action, injected.as_deref()).await,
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
