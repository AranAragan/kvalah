use kvalah_core::DeviceId;
use kvalah_governor::Sensors;
use kvalah_security::SyntheticSecretStore;
use kvalah_storage::{Backend, Profile};
use kvalah_worker::{Config, Worker, WorkerError};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;
use std::{path::PathBuf, sync::Arc};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader, Stdin};
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Startup {
    config: Config,
    device: DeviceId,
    pkcs8: String,
    pairing: Option<String>,
    alias: Option<String>,
    #[serde(default)]
    enabled: bool,
    sensors: Option<Sensors>,
    #[cfg(feature = "fault-injection")]
    fault: Option<kvalah_worker::FaultPoint>,
    #[cfg(feature = "fault-injection")]
    evaluation_fixture: Option<kvalah_worker::EvaluationFixture>,
    #[cfg(feature = "fault-injection")]
    #[serde(default)]
    prove_expired_storage_grant: bool,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Status,
    StorageControlProbe,
    Sensors { sample: Sensors },
    Pause { value: bool },
    AdminPause { value: bool },
    Enable { value: bool },
    FusionConsent { value: bool },
    Yield { priority: u8 },
    Stop,
}

fn lab_error(error: WorkerError) -> String {
    if let WorkerError::Transport(detail) = &error {
        eprintln!(
            "{}",
            json!({"code":detail.code,"category":format!("{:?}",detail.category),
                "phase":detail.phase.map(|phase| format!("{phase:?}")),"http_status":detail.http_status})
        );
    }
    error.to_string()
}

async fn next<T: DeserializeOwned>(
    input: &mut BufReader<Stdin>,
) -> Result<Option<T>, &'static str> {
    const LIMIT: u64 = 64 * 1024;
    let mut bytes = Vec::new();
    if input
        .take(LIMIT + 1)
        .read_until(b'\n', &mut bytes)
        .await
        .map_err(|_| "STDIN")?
        == 0
    {
        return Ok(None);
    }
    if bytes.len() as u64 > LIMIT {
        return Err("TOO_LARGE");
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "INVALID_SCHEMA")
}

#[tokio::main]
async fn main() {
    if let Err(code) = run().await {
        println!("{}", json!({"error":code}));
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next().ok_or("SETUP_REQUIRED")?;
    #[cfg(unix)]
    if mode == "guard-sidecar" {
        let path = args.next().map(PathBuf::from).ok_or("SETUP_REQUIRED")?;
        let owner = args
            .next()
            .and_then(|value| value.to_str()?.parse().ok())
            .ok_or("SETUP_REQUIRED")?;
        if args.next().is_some() {
            return Err("INVALID_SCHEMA".into());
        }
        return kvalah_platform::guard_sidecar(&path, owner)
            .map_err(|_| "SIDECAR_REAP_FAILED".into());
    }
    let profile = args.next().map(PathBuf::from).ok_or("SETUP_REQUIRED")?;
    if args.next().is_some() || !profile.is_absolute() {
        return Err("INVALID_SCHEMA".into());
    }
    let mut input = BufReader::new(tokio::io::stdin());
    let mut startup: Startup = next(&mut input).await?.ok_or("SETUP_REQUIRED")?;
    if cfg!(unix) {
        startup.config.unix_guard = Some(std::env::current_exe().map_err(|_| "SETUP_REQUIRED")?);
    }
    let key = Zeroizing::new(startup.pkcs8);
    let keys = Arc::new(
        SyntheticSecretStore::from_pkcs8_b64(startup.device.clone(), &key)
            .map_err(|e| e.code.name())?,
    );
    drop(key);
    let worker = if mode == "new" {
        let profile = Profile::create(&profile, Backend::Rust).map_err(|e| e.code.name())?;
        Worker::pair(
            profile,
            startup.config,
            startup.device,
            keys,
            startup.pairing.as_deref().ok_or("SETUP_REQUIRED")?,
            startup.alias.as_deref().ok_or("SETUP_REQUIRED")?,
        )
        .await
        .map_err(lab_error)?
    } else if mode == "open" && startup.pairing.is_none() {
        let profile = Profile::open(&profile).map_err(|e| e.code.name())?;
        let w = Worker::reopen(profile, startup.config, keys)
            .await
            .map_err(lab_error)?;
        if w.device() != &startup.device {
            return Err("BAD_SIGNATURE".into());
        }
        w
    } else {
        return Err("INVALID_SCHEMA".into());
    };
    if let Some(sample) = startup.sensors {
        worker.set_sensors(sample);
    }
    worker.enable_locally(startup.enabled);
    #[cfg(feature = "fault-injection")]
    if let Some(point) = startup.fault {
        worker.arm_fault(point);
    }
    #[cfg(feature = "fault-injection")]
    if let Some(fixture) = startup.evaluation_fixture {
        worker
            .enable_evaluation_fixture(fixture)
            .map_err(|e| e.to_string())?;
    }
    #[cfg(feature = "fault-injection")]
    if startup.prove_expired_storage_grant {
        worker.enable_storage_expiry_probe();
    }
    let handle = tokio::spawn({
        let worker = worker.clone();
        async move { worker.run().await }
    });
    println!(
        "{}",
        json!({"started":true,"device_id":worker.device(),"pid":std::process::id()})
    );
    loop {
        match next::<Command>(&mut input).await {
            Ok(Some(Command::Status)) => {
                println!("{}", json!({"status":worker.snapshot()}));
                continue;
            }
            Ok(Some(Command::StorageControlProbe)) => {
                let result = match worker.storage_control_rtt().await {
                    Ok(rtt) => json!({"rtt_ms":rtt}),
                    Err(error) => json!({"probe_error":error.code()}),
                };
                println!("{result}");
                continue;
            }
            Ok(Some(Command::Sensors { sample })) => worker.set_sensors(sample),
            Ok(Some(Command::Pause { value })) => worker.pause_locally(value),
            Ok(Some(Command::AdminPause { value })) => worker.pause_administratively(value),
            Ok(Some(Command::Enable { value })) => worker.enable_locally(value),
            Ok(Some(Command::FusionConsent { value })) => {
                if let Err(error) = worker.set_fusion_consent(value) {
                    println!("{}", json!({"error":error.code()}));
                    continue;
                }
            }
            Ok(Some(Command::Yield { priority })) => {
                println!("{}", json!({"yielding":worker.request_yield(priority)}));
                continue;
            }
            Ok(Some(Command::Stop) | None) => break,
            Err(error) => {
                println!("{}", json!({"error":error}));
                break;
            }
        }
        println!("{}", json!({"ok":true}));
    }
    worker.stop();
    handle
        .await
        .map_err(|_| "UNAVAILABLE")?
        .map_err(|e| e.to_string())?;
    println!("{}", json!({"stopped":true,"status":worker.snapshot()}));
    Ok(())
}
