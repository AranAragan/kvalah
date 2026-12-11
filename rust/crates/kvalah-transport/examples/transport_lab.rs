use bytes::Bytes;
use hyper::{Request, Response};
use kvalah_core::{DeviceId, Timestamp};
use kvalah_security::{
    IsolatedReplayStore, Kc2Headers, Kc2Request, PublicIdentity, RegisteredDevice,
    SyntheticSecretStore,
};
use kvalah_transport::{
    CancellationToken, Channel, Client, Diagnostic, Limits, RequestBody, TransportError,
    server::LocalServer, signed_request,
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::Read,
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpListener, time::sleep};
const DEVICE: &str = "synthetic-loopback";
const RENEW: &str = "/v2/fusion/work/12345678-1234-4567-8000-000000000001/renew";
const PAYLOAD: &str = r#"{"session_id":"session-alpha","text":"Привет 🌍"}"#;
fn time() -> Timestamp {
    Timestamp::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64,
    )
    .unwrap()
}
fn problem(status: u16, code: &str) -> Response<Bytes> {
    Response::builder()
        .status(status)
        .header("retry-after", "1")
        .body(Bytes::from(
            json!({"error":{"code":code,"correlation_id":"lab-correlation"}}).to_string(),
        ))
        .unwrap()
}
async fn server(dir: &Path) {
    let pem = CertificateDer::from(fs::read(dir.join("leaf.der")).unwrap());
    let key = PrivatePkcs8KeyDer::from(fs::read(dir.join("key.der")).unwrap()).into();
    let pubkey = Arc::new(
        PublicIdentity::from_spki_b64(&fs::read_to_string(dir.join("spki")).unwrap()).unwrap(),
    );
    let ledger = Arc::new(IsolatedReplayStore::new(128));
    let service = LocalServer::new(
        TcpListener::bind(("127.0.0.1", 0)).await.unwrap(),
        pem,
        key,
        Limits::default(),
    )
    .unwrap();
    let stop = CancellationToken::new();
    let end = stop.clone();
    std::thread::spawn(move || {
        let _ = std::io::stdin().read(&mut [0]);
        end.cancel();
    });
    println!(
        "{}",
        json!({"endpoint":format!("https://{}",service.address().unwrap())})
    );
    service
        .serve(
            move |req| {
                let ledger = ledger.clone();
                let key = pubkey.clone();
                async move {
                    match req.uri().path() {
                        "/v2/health/live" => Response::new(Bytes::from_static(br#"{"ok":true}"#)),
                        "/v2/echo" => {
                            let headers: Vec<_> = req
                                .headers()
                                .iter()
                                .map(|(n, v)| (n.as_str(), v.to_str().unwrap_or("")))
                                .collect();
                            let verified = || {
                                let h = Kc2Headers::parse(&headers)?;
                                let id: DeviceId = DEVICE.parse()?;
                                let signed = h.request(
                                    req.method().as_str(),
                                    req.uri().path_and_query().unwrap().as_str(),
                                    req.body(),
                                );
                                signed
                                    .authenticate(
                                        h.signature,
                                        RegisteredDevice { id: &id, key: &key },
                                        time(),
                                        ledger.as_ref(),
                                    )?
                                    .check_session(Some(&"session-alpha".parse()?))
                            };
                            match verified() {
                                Ok(()) => {
                                    if req.method() == hyper::Method::PUT {
                                        // Body bytes reached the authenticated receiver before the response.
                                        sleep(Duration::from_millis(350)).await;
                                    }
                                    Response::new(req.into_body())
                                }
                                Err(e) => problem(403, e.code.name()),
                            }
                        }
                        "/v2/slow" => {
                            sleep(Duration::from_millis(350)).await;
                            Response::new(Bytes::new())
                        }
                        "/v2/peer-bulk" => Response::new(Bytes::from(vec![0x5a; 256 << 10])),
                        "/v2/429" => problem(429, "RATE_LIMITED"),
                        "/v2/503" => problem(503, "UNAVAILABLE"),
                        "/v2/redirect" => problem(302, "UNUSED"),
                        _ => problem(404, "NOT_FOUND"),
                    }
                }
            },
            stop,
        )
        .await
        .unwrap();
}

async fn adaptive_upload(dir: &Path, origin: &str, pin: &str) -> Value {
    use kvalah_transport::traffic::{Pacing, TrafficController};
    let client = Client::new_with_traffic(
        origin,
        pin,
        Limits::default(),
        Some(TrafficController::new(64_000, Pacing::Adaptive).unwrap()),
    )
    .unwrap();
    let width = client.managed_upload_part_width().unwrap() as usize;
    let mut payload = br#"{"session_id":"session-alpha","data":""#.to_vec();
    payload.resize(width - 2, b'x');
    payload.extend_from_slice(br#""}"#);
    let device: DeviceId = DEVICE.parse().unwrap();
    let keys = SyntheticSecretStore::from_pkcs8_b64(
        device.clone(),
        &fs::read_to_string(dir.join("synthetic-identity")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        client
            .check_upload_window(4 << 20, true, Duration::from_secs(180))
            .unwrap_err()
            .code,
        "RESOURCE_POLICY_BLOCKED"
    );
    let make = |nonce| {
        signed_request(
            &keys,
            &Kc2Request {
                method: "PUT",
                target: "/v2/echo",
                body: &payload,
                timestamp: time(),
                nonce,
                device: &device,
            },
        )
        .unwrap()
    };
    let stop = CancellationToken::new();
    let cancel = stop.clone();
    let timer = tokio::spawn(async move {
        sleep(Duration::from_millis(100)).await;
        cancel.cancel()
    });
    let stopped = client
        .request_managed_upload(
            make("aaaabbbbccccddddaaaabbbbccccdddd"),
            &mut Vec::new(),
            &stop,
        )
        .await
        .err()
        .unwrap();
    timer.await.unwrap();
    assert_eq!(stopped.category, Diagnostic::Cancelled);
    let start = Instant::now();
    let mut reply = Vec::new();
    client
        .request_managed_upload(
            make("abcdabcdabcdabcdabcdabcdabcdabcd"),
            &mut reply,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(reply, payload);
    json!({"status":"PASS","signed_receiver_bytes":reply.len(),"configured_bps":64000,
        "legacy_part_rejected":true,"cancelled_first_request":true,"wall_ms":start.elapsed().as_secs_f64()*1000.})
}
fn req(path: &str) -> Request<RequestBody> {
    Request::builder()
        .uri(path)
        .body(RequestBody::default())
        .unwrap()
}
async fn get(c: &Client, path: &str) -> Result<(Value, bool), TransportError> {
    let mut bytes = Vec::new();
    let r = c
        .request(
            Channel::Control,
            req(path),
            &mut bytes,
            &CancellationToken::new(),
        )
        .await?;
    Ok((
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        r.reused,
    ))
}
async fn matrix(dir: &Path, origin: &str, pin: &str) -> Value {
    let c = Client::new(origin, pin, Limits::default()).unwrap();
    let (health, _) = get(&c, "/v2/health/live").await.unwrap();
    let (_, reused) = get(&c, "/v2/health/live").await.unwrap();
    assert!(reused);
    let dev: DeviceId = DEVICE.parse().unwrap();
    let store = SyntheticSecretStore::from_pkcs8_b64(
        dev.clone(),
        &fs::read_to_string(dir.join("synthetic-identity")).unwrap(),
    )
    .unwrap();
    let ts = time();
    let mut nonce = [0u8; 16];
    rustls::crypto::aws_lc_rs::default_provider()
        .secure_random
        .fill(&mut nonce)
        .unwrap();
    let nonce = nonce.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let auth = Kc2Request {
        method: "POST",
        target: "/v2/echo?sample=1",
        body: PAYLOAD.as_bytes(),
        timestamp: ts,
        nonce: &nonce,
        device: &dev,
    };
    let mut data = Vec::new();
    c.request(
        Channel::Control,
        signed_request(&store, &auth).unwrap(),
        &mut data,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(data, PAYLOAD.as_bytes());
    let mut faults = Vec::new();
    for (code, expected) in [
        ("429", "RATE_LIMITED"),
        ("503", "UNAVAILABLE"),
        ("redirect", "FORBIDDEN_SCOPE"),
    ] {
        let e = get(&c, &format!("/v2/{code}")).await.unwrap_err();
        assert_eq!(e.code, expected);
        if code != "redirect" {
            assert_eq!(e.correlation_id.as_deref(), Some("lab-correlation"));
            assert_eq!(e.retry_after, Some(Duration::from_secs(1)));
        }
        faults.push(e.code);
    }
    let wrong = Client::new(origin, &"00".repeat(32), Limits::default()).unwrap();
    let denied = get(&wrong, "/v2/health/live").await.unwrap_err();
    assert_eq!(denied.category, Diagnostic::PinMismatch);
    let hold = CancellationToken::new();
    let stop = hold.clone();
    tokio::spawn(async move {
        sleep(Duration::from_millis(25)).await;
        stop.cancel();
    });
    let cancel_t = Instant::now();
    let e = c
        .request(Channel::Control, req("/v2/slow"), &mut Vec::new(), &hold)
        .await
        .err()
        .unwrap();
    assert_eq!(e.category, Diagnostic::Cancelled);
    let cancel_ms = cancel_t.elapsed().as_secs_f64() * 1000.0;
    let tightened = Client::new(
        origin,
        pin,
        Limits {
            response: Duration::from_millis(40),
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(
        get(&tightened, "/v2/slow").await.unwrap_err().category,
        Diagnostic::ResponseTimeout
    );
    assert_eq!(
        get(&c, "/v2/health/live").await.unwrap().0,
        json!({"ok":true})
    );
    c.close();
    json!({"health":health,"echo":serde_json::from_slice::<Value>(&data).unwrap(),"errors":faults,"reused":reused,"pin_rejected":true,
      "cancelled":true,"cancel_ms":cancel_ms,"recovered":true,"response_timeout":true})
}
async fn oracle_renew(dir: &Path, origin: &str, pin: &str) -> Value {
    let dev: DeviceId = DEVICE.parse().unwrap();
    let store = SyntheticSecretStore::from_pkcs8_b64(
        dev.clone(),
        &fs::read_to_string(dir.join("synthetic-identity")).unwrap(),
    )
    .unwrap();
    let c = Client::new(origin, pin, Limits::default()).unwrap();
    let auth = Kc2Request {
        method: "POST",
        target: RENEW,
        body: PAYLOAD.as_bytes(),
        timestamp: time(),
        nonce: "fa112233445566778899aabbccddeeff",
        device: &dev,
    };
    let mut raw = Vec::new();
    let reply = c
        .request(
            Channel::Control,
            signed_request(&store, &auth).unwrap(),
            &mut raw,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(
        value["input"],
        serde_json::from_str::<Value>(PAYLOAD).unwrap()
    );
    assert_eq!(value["correlation_id"], reply.correlation_id);
    let replay = c
        .request(
            Channel::Control,
            signed_request(&store, &auth).unwrap(),
            &mut Vec::new(),
            &CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(replay.code, "REPLAY");
    json!({"oracle":"compute/coordinator/api.mjs","correlation_bind":true,"body_echo":true,"replay":replay.code})
}
async fn fault(origin: &str, pin: &str) -> Value {
    let client = Client::new(
        origin,
        pin,
        Limits {
            read: Duration::from_millis(100),
            body_bytes: 32 * 1024,
            ..Limits::default()
        },
    )
    .unwrap();
    for (path, expected) in [
        ("/v2/reset-body", Diagnostic::ConnectionReset),
        ("/v2/pause-body", Diagnostic::ResponseTimeout),
        ("/v2/large", Diagnostic::Limit),
    ] {
        assert_eq!(
            get(&client, path).await.unwrap_err().category,
            expected,
            "{path}"
        );
    }
    let upload = Request::builder()
        .method("POST")
        .uri("/v2/drop")
        .body(RequestBody::reader(&b"one-update"[..], 10))
        .unwrap();
    let lost = client
        .request(
            Channel::Data,
            upload,
            &mut Vec::new(),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(lost.err().unwrap().category, Diagnostic::ConnectionReset);
    let c = client.clone();
    let held = tokio::spawn(async move {
        c.request(
            Channel::Data,
            req("/v2/slow"),
            &mut Vec::new(),
            &CancellationToken::new(),
        )
        .await
    });
    sleep(Duration::from_millis(25)).await;
    let saturated = client
        .request(
            Channel::Data,
            req("/v2/slow"),
            &mut Vec::new(),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(saturated.err().unwrap().category, Diagnostic::QueueFull);
    assert!(get(&client, "/v2/health/live").await.is_ok());
    assert!(held.await.unwrap().is_ok());
    let (mut slow_reader, mut sink) = tokio::io::duplex(8);
    let other = Client::new(origin, pin, Limits::default()).unwrap();
    let writing = other.clone();
    let bulk = tokio::spawn(async move {
        writing
            .request(
                Channel::Data,
                req("/v2/slow-reader"),
                &mut sink,
                &CancellationToken::new(),
            )
            .await
    });
    let mut first = [0; 1];
    tokio::io::AsyncReadExt::read_exact(&mut slow_reader, &mut first)
        .await
        .unwrap();
    assert!(!bulk.is_finished());
    assert!(get(&other, "/v2/health/live").await.is_ok());
    let mut rest = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut slow_reader, &mut rest)
        .await
        .unwrap();
    assert_eq!(rest.len() + first.len(), 24 * 1024);
    assert_eq!(bulk.await.unwrap().unwrap().bytes, 24 * 1024);
    let connection = kvalah_transport::lifecycle::Connection::new(3);
    let start = Instant::now();
    connection
        .recover(
            |_| async { get(&client, "/v2/restart").await.map(|_| ()) },
            || time().get(),
            || 0,
        )
        .await
        .unwrap();
    let observed = connection.snapshot();
    assert_eq!(observed.attempts, 2);
    json!({"tcp_drop":true,"partial_body_reset":true,"body_timeout":true,"bounded_length":true,"data_queue_bounded":true,"control_active":true,
        "slow_reader_bytes":24*1024,"sink_buffer_bytes":8,"restart_recovered":true,"restart_attempts":observed.attempts,"restart_ms":start.elapsed().as_secs_f64()*1000.0})
}
async fn bench(origin: &str, pin: &str, count: usize) -> Value {
    let c = Client::new(origin, pin, Limits::default()).unwrap();
    let now = Instant::now();
    assert_eq!(
        get(&c, "/v2/health/live").await.unwrap().0,
        json!({"ok":true})
    );
    let cold = now.elapsed().as_secs_f64() * 1e3;
    for _ in 0..32 {
        get(&c, "/v2/health/live").await.unwrap();
    }
    let mut samples = Vec::new();
    let mut reuse = 0;
    for loaded in [false, true] {
        let bulk = c.clone();
        let (mut recv, mut sender) = (None, None);
        if loaded {
            let child = tokio::spawn(async move {
                let mut buf = Vec::new();
                bulk.request(
                    Channel::Data,
                    req("/v2/bulk"),
                    &mut buf,
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
                buf.len()
            });
            recv = Some(child);
            // The fixture exposes a real barrier after writing the first chunk.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                assert!(Instant::now() < deadline, "bulk start deadline");
                if get(&c, "/v2/bulk-active").await.unwrap().0["active"] == true {
                    break;
                }
                tokio::task::yield_now().await;
            }
            sender = Some(Instant::now());
        }
        let mut lat = Vec::with_capacity(count);
        for _ in 0..count {
            let t = Instant::now();
            let (payload, reused) = get(&c, "/v2/health/live").await.unwrap();
            assert_eq!(payload, json!({"ok":true}));
            lat.push(t.elapsed().as_secs_f64() * 1e3);
            if reused {
                reuse += 1;
            }
        }
        if let Some(child) = recv {
            // Complete the controlled transfer only after the measured control window.
            get(&c, "/v2/bulk-finish").await.unwrap();
            assert!(child.await.unwrap() > 0);
        }
        samples.push(json!({"mode":if loaded{"bulk"}else{"idle"},"ms":lat,"bulk_wall_ms":sender.map(|t|t.elapsed().as_secs_f64()*1e3)}));
    }
    c.close();
    json!({"cold_first_https_ms":cold,"control_reused":reuse,"samples":samples})
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let a: Vec<String> = env::args().collect();
    match a[1].as_str() {
        "server" => {
            server(Path::new(&a[2])).await;
        }
        "tls-fault" => {
            let c = Client::new(&a[2], &a[3], Limits::default()).unwrap();
            let e = get(&c, "/v2/health/live").await.unwrap_err();
            let expected = if a.get(4).is_some_and(|value| value == "pin") {
                Diagnostic::PinMismatch
            } else {
                Diagnostic::TlsError
            };
            assert_eq!(e.category, expected);
            println!("{}", json!({"rejected":true,"wire":e.code}));
        }
        "matrix" => println!("{}", matrix(Path::new(&a[2]), &a[3], &a[4]).await),
        "adaptive-upload" => println!("{}", adaptive_upload(Path::new(&a[2]), &a[3], &a[4]).await),
        "oracle" => println!("{}", oracle_renew(Path::new(&a[2]), &a[3], &a[4]).await),
        "fault" => println!("{}", fault(&a[2], &a[3]).await),
        "cold" => {
            let c = Client::new(&a[2], &a[3], Limits::default()).unwrap();
            let start = Instant::now();
            assert_eq!(
                get(&c, "/v2/health/live").await.unwrap().0,
                json!({"ok":true})
            );
            let cold = start.elapsed();
            let warm = Instant::now();
            assert_eq!(
                get(&c, "/v2/health/live").await.unwrap().0,
                json!({"ok":true})
            );
            println!(
                "{}",
                json!({"cold_first_https_ms":cold.as_secs_f64()*1e3,"warm_https_ms":warm.elapsed().as_secs_f64()*1e3})
            );
        }
        "peer-key-exchange" => {
            let client = Client::new(&a[2], &a[3], Limits::default()).unwrap();
            let start = Instant::now();
            assert_eq!(
                get(&client, "/v2/health/live").await.unwrap().0,
                json!({"ok":true})
            );
            let cold = start.elapsed().as_micros();
            let start = Instant::now();
            assert!(get(&client, "/v2/health/live").await.unwrap().1);
            let warm = start.elapsed().as_micros();
            let start = Instant::now();
            let mut reused = Vec::new();
            for _ in 0..4 {
                let mut part = Vec::new();
                let response = client
                    .request(
                        Channel::Data,
                        req("/v2/peer-bulk"),
                        &mut part,
                        &CancellationToken::new(),
                    )
                    .await
                    .unwrap();
                assert_eq!(part, vec![0x5a; 256 << 10]);
                reused.push(response.reused);
            }
            assert_eq!(reused, [false, true, true, true]);
            let bulk = start.elapsed().as_micros();
            client.close();
            println!(
                "{}",
                json!({"cold_us":cold,"warm_us":warm,"bulk_us":bulk,"bulk_bytes":4 * (256 << 10),"data_reuse":reused})
            );
        }
        "bench" => println!("{}", bench(&a[2], &a[3], a[4].parse().unwrap()).await),
        _ => panic!("unknown mode"),
    }
}
