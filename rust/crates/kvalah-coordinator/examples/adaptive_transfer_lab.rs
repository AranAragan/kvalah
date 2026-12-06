use bytes::Bytes;
use http::{Request, Response, StatusCode};
use kvalah_core::{DeviceId, ErrorCode, KvalahError, Timestamp};
use kvalah_protocol::hash::{sha256, sha256_file};
use kvalah_security::{
    IsolatedReplayStore, Kc2Headers, Kc2Request, RegisteredDevice, SecretStore,
    SyntheticSecretStore,
};
use kvalah_storage::{StreamLayout, StreamStore};
use kvalah_transport::{
    CancellationToken, Channel, Client, Diagnostic, Limits, TransportError,
    adaptive::DataTransfer,
    server::{Ingress, LocalServer, ServerCapacity},
    signed_request,
    traffic::{Pacing, TrafficController},
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use std::{
    env, fs,
    fs::File,
    io::{Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::net::TcpListener;

const CAP: usize = 4 << 20;
const FIXTURE_DEVICE: &str = "synthetic-transfer-lab";
const CONTROL: &str = "/v2/net-lab/control";
const PART: &str = "/v2/net-lab/parts/";

fn stamp() -> Timestamp {
    (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64)
        .try_into()
        .unwrap()
}

fn keys(root: &Path) -> SyntheticSecretStore {
    SyntheticSecretStore::from_pkcs8_b64(
        FIXTURE_DEVICE.parse().unwrap(),
        &fs::read_to_string(root.join("fixture.key")).unwrap(),
    )
    .unwrap()
}

fn layout(root: &Path) -> StreamLayout {
    serde_json::from_slice(&fs::read(root.join("layout.json")).unwrap()).unwrap()
}

fn prepare(root: &Path, mib: u64, chunk_kib: usize) {
    assert!([32, 512, 2048].contains(&mib));
    assert!([256, 512, 1024, 2048, 4096].contains(&chunk_kib));
    let mut source = File::create_new(root.join("source.bin")).unwrap();
    let mut block: Vec<u8> = (0..1 << 20)
        .map(|i| ((i * 131 + (i >> 7)) & 255) as u8)
        .collect();
    for index in 0..mib {
        block[..8].copy_from_slice(&index.to_le_bytes());
        source.write_all(&block).unwrap();
    }
    source.sync_all().unwrap();
    let mut input = File::open(root.join("source.bin")).unwrap();
    let bytes = mib << 20;
    let descriptor =
        StreamLayout::index_with_parts(&mut input, bytes, (chunk_kib * 1024) as u64).unwrap();
    descriptor.validate().unwrap();
    let mut out = File::create_new(root.join("layout.json")).unwrap();
    serde_json::to_writer(&mut out, &descriptor).unwrap();
    println!(
        "{}",
        json!({"prepared_bytes":descriptor.bytes,"artifact":descriptor.sha256,"chunk_bytes":descriptor.chunk_bytes})
    );
}

fn failure(status: StatusCode, code: &str) -> Response<Bytes> {
    Response::builder()
        .status(status)
        .body(Bytes::from(json!({"error":{"code":code}}).to_string()))
        .unwrap()
}

async fn serve(root: &Path, certs: &Path, port: u16, traffic: Option<TrafficController>) {
    let device: DeviceId = FIXTURE_DEVICE.parse().unwrap();
    let identity = keys(certs).identity().clone();
    let replay = IsolatedReplayStore::new(16_384);
    let source = root.join("source.bin");
    let descriptor = Arc::new(layout(root));
    let cert = CertificateDer::from(fs::read(certs.join("leaf.der")).unwrap());
    let key = PrivatePkcs8KeyDer::from(fs::read(certs.join("tls.key.der")).unwrap()).into();
    let mut service = LocalServer::new(
        TcpListener::bind(("127.0.0.1", port)).await.unwrap(),
        cert,
        key,
        Limits {
            body_bytes: CAP,
            ..Limits::default()
        },
    )
    .unwrap();
    if let Some(pacer) = &traffic {
        service = service.with_traffic(pacer.clone());
    }
    let stop = CancellationToken::new();
    let end = stop.clone();
    let _parent = std::thread::spawn(move || {
        let _ = std::io::stdin().read(&mut [0]);
        end.cancel();
    });
    println!(
        "{}",
        json!({"origin":format!("https://{}", service.address().unwrap())})
    );
    let check = move |req: &Request<Bytes>| {
        let headers: Vec<_> = req
            .headers()
            .iter()
            .map(|(n, v)| (n.as_str(), v.to_str().unwrap_or("")))
            .collect();
        let headers = Kc2Headers::parse(&headers)?;
        headers
            .request(
                req.method().as_str(),
                req.uri().path_and_query().unwrap().as_str(),
                req.body(),
            )
            .authenticate(
                headers.signature,
                RegisteredDevice {
                    id: &device,
                    key: &identity,
                },
                stamp(),
                &replay,
            )?;
        Ok::<_, KvalahError>(())
    };
    service
        .serve_bounded(
            ServerCapacity {
                connections: 12,
                requests: 8,
                transfers: 1,
            },
            |_, uri| Ingress {
                body_limit: 1024,
                transfer: uri.path() != CONTROL,
                require_length: true,
                managed_upload: false,
            },
            move |req| {
                let authenticated = check(&req);
                let source = source.clone();
                let descriptor = descriptor.clone();
                let traffic = traffic.clone();
                async move {
                    if let Err(error) = authenticated {
                        return failure(StatusCode::FORBIDDEN, error.code.name());
                    }
                    if req.method() != "GET" {
                        return failure(StatusCode::FORBIDDEN, "FORBIDDEN_SCOPE");
                    }
                    if req.uri().path() == CONTROL {
                        if let (Some(pacer), Some(raw)) = (&traffic, req.uri().query()) {
                            let fields = url::form_urlencoded::parse(raw.as_bytes())
                                .collect::<std::collections::BTreeMap<_,_>>();
                            let number = |name| fields.get(name).and_then(|n| n.parse::<u64>().ok());
                            if let (Some(bytes), Some(window)) = (number("bytes"), number("window_ms")) {
                                pacer.observe_delivery(bytes, Duration::from_millis(window));
                            }
                            if let Some(rtt) = number("rtt_us") {
                                pacer.observe_control(Duration::from_micros(rtt));
                            }
                            if env::var_os("KVALAH_LAB_PROFILE_PHASES").is_some() {
                                println!("{}", json!({"at_ms":stamp().get(),"rate_bytes_s":pacer.rate_bytes_s()}));
                            }
                        }
                        return Response::new(Bytes::from_static(b"ok"));
                    }
                    let index = req
                        .uri()
                        .path()
                        .strip_prefix(PART)
                        .and_then(|v| v.parse::<usize>().ok());
                    let Some(index) = index.filter(|&i| i < descriptor.parts.len()) else {
                        return failure(StatusCode::NOT_FOUND, "NOT_FOUND");
                    };
                    println!("{}", json!({"served":index}));
                    let data = tokio::task::spawn_blocking(move || {
                        descriptor.read_part(&mut File::open(source).unwrap(), index)
                    })
                    .await;
                    match data {
                        Ok(Ok(data)) => Response::new(Bytes::from(data)),
                        _ => failure(StatusCode::SERVICE_UNAVAILABLE, "UNAVAILABLE"),
                    }
                }
            },
            stop,
        )
        .await
        .unwrap();
}

fn request(keys: &SyntheticSecretStore, path: &str) -> Request<kvalah_transport::RequestBody> {
    let mut random = [0; 16];
    getrandom::fill(&mut random).unwrap();
    let nonce = random
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    signed_request(
        keys,
        &Kc2Request {
            method: "GET",
            target: path,
            body: &[],
            timestamp: stamp(),
            nonce: &nonce,
            device: &FIXTURE_DEVICE.parse().unwrap(),
        },
    )
    .unwrap()
}

async fn part(
    client: &Client,
    keys: &SyntheticSecretStore,
    index: usize,
    part: kvalah_storage::Artifact,
    read: Option<Duration>,
    stop: &CancellationToken,
    profile: bool,
) -> Result<Vec<u8>, TransportError> {
    let expected = part.bytes as usize;
    let req = request(keys, &format!("{PART}{index}"));
    let mut body = Vec::with_capacity(expected);
    let started = Instant::now();
    let received = match read {
        Some(read) => {
            client
                .request_part(req, &mut body, stop, expected, read)
                .await
        }
        None => client.request(Channel::Data, req, &mut body, stop).await,
    };
    let reply = match received {
        Ok(reply) => reply,
        Err(error) => {
            println!(
                "{}",
                json!({"part":index,"failure":format!("{:?}",error.category),
                "phase":error.phase.map(|v|format!("{v:?}")),"wall_ms":millis(started.elapsed())})
            );
            return Err(error);
        }
    };
    if profile {
        println!(
            "{}",
            json!({"part":index,"reused":reply.reused,"timings":{
                "tcp_ms":reply.timings.connect.map(millis),"tls_ms":reply.timings.tls.map(millis),
                "headers_ms":millis(reply.timings.headers),"body_ms":millis(reply.timings.body)
            }})
        );
    }
    if reply.status != 200 || body.len() != expected || sha256(&body) != part.sha256 {
        return Err(TransportError::new(Diagnostic::Unknown, "HASH_MISMATCH"));
    }
    Ok(body)
}

fn millis(value: Duration) -> f64 {
    value.as_secs_f64() * 1000.
}

async fn heartbeat(
    client: &Client,
    keys: &SyntheticSecretStore,
    profile: &DataTransfer,
    done: CancellationToken,
) -> (u64, u64, Option<f64>) {
    let mut durations = Vec::new();
    let mut success = 0;
    let mut misses = 0;
    let mut previous = None;
    let mut ticker = tokio::time::interval(Duration::from_millis(250));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = done.cancelled() => break,
            _ = ticker.tick() => {},
        }
        let at = Instant::now();
        let (active, bytes) = client.receive_progress();
        let route = previous.map_or_else(
            || CONTROL.to_owned(),
            |(before, last_bytes, us)| {
                let window = at.saturating_duration_since(before).as_millis();
                let bytes = bytes.saturating_sub(last_bytes);
                format!("{CONTROL}?rtt_us={us}&bytes={bytes}&window_ms={window}")
            },
        );
        let result = client
            .request(
                Channel::Control,
                request(keys, &route),
                &mut Vec::new(),
                &done,
            )
            .await;
        if done.is_cancelled() {
            break;
        }
        if env::var_os("KVALAH_LAB_PROFILE_PHASES").is_some() {
            println!(
                "{}",
                json!({"control_at_ms":stamp().get(),"rtt_ms":millis(at.elapsed()),"data_active":active,"ok":result.is_ok()})
            );
        }
        if result.is_ok() {
            let elapsed = at.elapsed();
            profile.observe_rtt(elapsed);
            durations.push(millis(elapsed));
            previous = Some((at, bytes, elapsed.as_micros()));
            success += 1;
        } else {
            misses += 1;
        }
    }
    durations.sort_unstable_by(f64::total_cmp);
    let p95 = durations
        .get((durations.len() * 95).div_ceil(100).saturating_sub(1))
        .copied();
    (success, misses, p95)
}

async fn receive(
    root: &Path,
    certs: &Path,
    destination: &Path,
    origin: &str,
    mode: &str,
    limit_ms: u64,
) -> Value {
    assert!(matches!(mode, "base" | "adaptive" | "control"));
    let descriptor = layout(root);
    let pin = sha256(&fs::read(certs.join("leaf.der")).unwrap()).to_string();
    let client = Client::new(origin, &pin, Limits::default()).unwrap();
    let keys = keys(certs);
    let profile = env::var_os("KVALAH_LAB_PROFILE_PHASES").is_some();
    let metrics = Arc::new(DataTransfer::default());
    let end = CancellationToken::new();
    let stop = end.clone();
    let timer = (limit_ms != 0).then(|| {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(limit_ms)).await;
            stop.cancel();
        })
    });
    let capture = async {
        let started = Instant::now();
        if mode == "control" {
            assert!(limit_ms > 0);
            end.cancelled().await;
            return (started.elapsed(), Ok(None));
        }
        let store = Arc::new(StreamStore::open_staging(destination, descriptor.bytes).unwrap());
        let dynamic = metrics.clone();
        let baseline = mode == "base";
        let groups = move || {
            if baseline { 1 } else { dynamic.commit_group() }
        };
        let fetch = |index, artifact: kvalah_storage::Artifact| {
            let client = &client;
            let metrics = &metrics;
            let keys = &keys;
            let end = &end;
            async move {
                println!("{}", json!({"requesting":index}));
                let result = if mode == "base" {
                    part(client, keys, index, artifact, None, end, profile).await
                } else {
                    metrics
                        .read(
                            artifact.bytes as usize,
                            Duration::from_secs(120),
                            end,
                            |read| part(client, keys, index, artifact, Some(read), end, profile),
                        )
                        .await
                };
                result.map_err(|e| {
                    KvalahError::new(
                        e.code.parse().unwrap_or(ErrorCode::Unavailable),
                        format!("{:?}", e.category),
                    )
                })
            }
        };
        let received = if profile {
            store
                .receive_async_profiled::<KvalahError, _, _>(descriptor.clone(), groups, fetch)
                .await
        } else {
            store
                .receive_async::<KvalahError, _, _>(descriptor.clone(), groups, fetch)
                .await
                .map(|(receipt, file)| (receipt, file, None))
        };
        end.cancel();
        (started.elapsed(), received.map(Some))
    };
    let ((elapsed, observed), (controls, misses, control_p95)) =
        tokio::join!(capture, heartbeat(&client, &keys, &metrics, end.clone()));
    if let Some(timer) = timer {
        timer.abort();
    }
    client.close();
    let mut entry = json!({
        "mode":mode,"bytes":descriptor.bytes,"wall_ms":elapsed.as_secs_f64()*1000.,
        "control":{"completed":controls,"errors":misses,"p95_ms":control_p95}
    });
    match observed {
        Ok(Some((receipt, file, timings))) => {
            drop(file);
            let file = destination.join(descriptor.sha256.to_string());
            assert_eq!(sha256_file(file).unwrap(), descriptor.sha256);
            entry["artifact"] = json!(descriptor.sha256);
            entry["receipt"] = json!(receipt);
            entry["disk"] = json!(timings);
            entry["status"] = json!("PASS");
        }
        Ok(None) => entry["status"] = json!("PASS"),
        Err(error) => {
            entry["status"] = json!("INCOMPLETE");
            entry["error"] = json!({"code":error.code.name(),"reason":error.to_string()});
        }
    }
    let observed = metrics.observation();
    entry["payload_bytes_received"] = json!(client.receive_progress().1);
    entry["data"] = json!({
        "goodput_bytes_s":observed.goodput_bytes_s,"recovery_ms":observed.last_recovery_ms,
        "interrupted":observed.interrupted_requests,"retried":observed.retried_requests,
        "completed":observed.successful_parts,"commit_group_end":metrics.commit_group()
    });
    if let Ok(usage) = kvalah_platform::process_usage() {
        entry["peak_rss_bytes"] = json!(usage.peak_rss_bytes);
        entry["cpu_us"] = json!(usage.cpu_us);
    }
    entry
}

#[tokio::main]
async fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        [mode, root, mib] if mode == "prepare" => {
            prepare(Path::new(root), mib.parse().unwrap(), 4096)
        }
        [mode, root, mib, chunk] if mode == "prepare" => prepare(
            Path::new(root),
            mib.parse().unwrap(),
            chunk.parse().unwrap(),
        ),
        [mode, root, certs, port] if mode == "serve" => {
            serve(
                Path::new(root),
                Path::new(certs),
                port.parse().unwrap(),
                None,
            )
            .await
        }
        [command, root, certs, port, mode, bits] if command == "serve" => {
            let mode = match mode.as_str() {
                "fixed" => Pacing::Fixed,
                "adaptive" => Pacing::Adaptive,
                "auto" => Pacing::Automatic,
                _ => panic!("unknown pacing policy"),
            };
            let pacer = if mode == Pacing::Automatic {
                TrafficController::automatic()
            } else {
                TrafficController::new(bits.parse().unwrap(), mode).unwrap()
            };
            serve(
                Path::new(root),
                Path::new(certs),
                port.parse().unwrap(),
                Some(pacer),
            )
            .await
        }
        [command, root, certs, destination, endpoint, mode, cancel_ms] if command == "receive" => {
            assert!(
                endpoint
                    .strip_prefix("https://")
                    .and_then(|addr| addr.parse::<SocketAddr>().ok())
                    .is_some_and(|addr| addr.ip().is_loopback())
            );
            let root = PathBuf::from(root);
            println!(
                "{}",
                receive(
                    &root,
                    Path::new(certs),
                    Path::new(destination),
                    endpoint,
                    mode,
                    cancel_ms.parse().unwrap()
                )
                .await
            );
        }
        _ => panic!("use prepare, serve or receive with a loopback fixture"),
    }
}
