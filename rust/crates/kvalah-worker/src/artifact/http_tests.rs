use super::*;
use crate::{Config, TransferMode, wire::Enrollment};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use ed25519_dalek::{
    Signer, SigningKey,
    pkcs8::{EncodePrivateKey, EncodePublicKey},
};
use http::{Request, Response};
use kvalah_core::DeviceId;
use kvalah_governor::{Policy, Resources, Sensors};
use kvalah_protocol::hash::sha256_reader;
use kvalah_security::{Kc2Request, PublicIdentity, WorkerSigningKey};
use kvalah_storage::{Backend, Profile, Store as Database};
use kvalah_transport::{
    Limits,
    server::{Ingress, LocalServer, ServerCapacity},
    traffic::{Pacing, TrafficController},
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use std::{
    cell::{Cell, RefCell},
    io::Cursor,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
};
use tokio::{
    net::TcpListener,
    time::{sleep, timeout},
};

fn tls_material(root: &Path) -> (CertificateDer<'static>, PrivateKeyDer<'static>, String) {
    let executable = std::env::var_os("KVALAH_TEST_OPENSSL")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            #[cfg(windows)]
            if let Some(program_files) = std::env::var_os("ProgramFiles") {
                let bundled = PathBuf::from(program_files).join(r"Git\usr\bin\openssl.exe");
                if bundled.is_file() {
                    return bundled;
                }
            }
            PathBuf::from("openssl")
        });
    std::fs::write(
        root.join("tls-fixture.cnf"),
        b"[req]\ndistinguished_name = subject\nprompt = no\nx509_extensions = leaf\n\
          [subject]\nCN = Kvalah Worker loopback fixture\n\
          [leaf]\nbasicConstraints = critical, CA:FALSE\nkeyUsage = critical, digitalSignature\n\
          extendedKeyUsage = serverAuth\nsubjectAltName = DNS:localhost, IP:127.0.0.1\n",
    )
    .unwrap();
    let result = std::process::Command::new(executable)
        .current_dir(root)
        .args([
            "req",
            "-x509",
            "-config",
            "tls-fixture.cnf",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-nodes",
            "-days",
            "1",
            "-keyout",
            "tls-key.pem",
            "-outform",
            "DER",
            "-out",
            "tls-leaf.der",
        ])
        .output()
        .expect("OpenSSL is required for this HTTPS fixture");
    assert!(
        result.status.success(),
        "OpenSSL could not issue the loopback test certificate"
    );
    let cert = std::fs::read(root.join("tls-leaf.der")).unwrap();
    let pin = sha256(&cert).to_string();
    let key = PrivateKeyDer::from_pem_file(root.join("tls-key.pem")).unwrap();
    (CertificateDer::from(cert), key, pin)
}

fn assert_signed(request: &Request<Bytes>, device: &DeviceId, key: &PublicIdentity) {
    let header = |name: &str| request.headers()[name].to_str().unwrap();
    assert_eq!(header("x-kc-device"), device.as_str());
    let signed = Kc2Request {
        method: request.method().as_str(),
        target: request.uri().path_and_query().unwrap().as_str(),
        body: request.body(),
        timestamp: Timestamp::try_from(header("x-kc-ts").parse::<u64>().unwrap()).unwrap(),
        nonce: header("x-kc-nonce"),
        device,
    };
    key.verify(&signed.signing_bytes().unwrap(), header("x-kc-sig"))
        .unwrap();
}

fn authority(until: Instant) -> Result<Duration> {
    let remaining = until.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        Err(failure(
            ErrorCode::LeaseExpired,
            "fixture authority expired",
        ))
    } else {
        Ok(remaining)
    }
}

fn hold_writer(worker: &Worker, fill: bool) -> (mpsc::Sender<()>, Vec<kvalah_storage::Ticket<()>>) {
    let (release, blocked) = mpsc::channel();
    let (entered, waiting) = mpsc::channel();
    let writer = worker.store.writer_for_test();
    let first = writer
        .read(Database::StoragePeer, move |_| {
            entered.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(8)).unwrap();
            Ok(())
        })
        .unwrap();
    waiting.recv_timeout(Duration::from_secs(3)).unwrap();
    let mut tickets = vec![first];
    if !fill {
        return (release, tickets);
    }
    loop {
        match writer.read(Database::StoragePeer, |_| Ok(())) {
            Ok(ticket) => tickets.push(ticket),
            Err(error) => {
                assert_eq!(error.code, ErrorCode::RateLimited);
                assert_eq!(tickets.len(), 32);
                return (release, tickets);
            }
        }
    }
}

#[tokio::test]
#[ignore = "uses OpenSSL to issue an ephemeral pinned loopback certificate"]
async fn signed_common_get_preserves_authority_and_exact_charge() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    let device: DeviceId = format!("dev-{}", "41".repeat(16)).parse().unwrap();
    let device_key = SigningKey::from_bytes(&[3; 32]);
    let coordinator = SigningKey::from_bytes(&[4; 32]);
    let coordinator_public = STANDARD.encode(
        coordinator
            .verifying_key()
            .to_public_key_der()
            .unwrap()
            .as_bytes(),
    );
    let bytes = Bytes::from((0..128 * 1024).map(|i| (i % 251) as u8).collect::<Vec<_>>());
    let size = bytes.len() as u64;
    let layout = StreamLayout::index_preferred(&mut Cursor::new(&bytes), size, size).unwrap();
    assert_eq!(layout.parts.len(), 1);
    let layout_bytes = serde_json::to_vec(&layout).unwrap();
    PublicIdentity::from_spki_b64(&coordinator_public)
        .unwrap()
        .verify(
            &layout_bytes,
            &STANDARD.encode(coordinator.sign(&layout_bytes).to_bytes()),
        )
        .unwrap();
    let keys: crate::wire::Keys = Arc::new(
        WorkerSigningKey::from_pkcs8_b64(
            device.clone(),
            &STANDARD.encode(device_key.to_pkcs8_der().unwrap().as_bytes()),
        )
        .unwrap(),
    );
    let key = keys.identity().clone();
    let signer = device.clone();
    let (cert, tls_key, pin) = tls_material(temp.path());
    let server = LocalServer::new(
        TcpListener::bind(("127.0.0.1", 0)).await.unwrap(),
        cert,
        tls_key,
        Limits::default(),
    )
    .unwrap()
    .with_traffic(TrafficController::new(1_000_000, Pacing::Fixed).unwrap());
    let origin = format!("https://{}", server.address().unwrap());
    let received = Arc::new(Mutex::new(Vec::new()));
    let requests = received.clone();
    let busy_attempts = Arc::new(AtomicUsize::new(0));
    let attempts = busy_attempts.clone();
    let hash = layout.parts[0].sha256.to_string();
    let exit = CancellationToken::new();
    let server_exit = exit.clone();
    let task = tokio::spawn(server.serve_bounded(
        ServerCapacity {
            connections: 8,
            requests: 8,
            transfers: 2,
        },
        |_, _| Ingress {
            body_limit: 1024,
            transfer: true,
            require_length: false,
            managed_upload: false,
        },
        move |request| {
            assert_signed(&request, &signer, &key);
            assert!(request.uri().path().ends_with(&hash));
            let mode = request.uri().path().split('/').nth(3).unwrap().to_owned();
            let nonce = request.headers()["x-kc-nonce"].to_str().unwrap().to_owned();
            requests.lock().unwrap().push((mode.clone(), nonce));
            let bytes = bytes.clone();
            let overloaded = matches!(mode.as_str(), "retry" | "deadline")
                && attempts.fetch_add(1, Ordering::Relaxed) == 0;
            async move {
                match mode.as_str() {
                    _ if overloaded => Response::builder()
                        .status(503)
                        .header("retry-after", "1")
                        .body(Bytes::from_static(
                            b"{\"error\":{\"code\":\"UNAVAILABLE\"}}",
                        ))
                        .unwrap(),
                    "cancel" => {
                        sleep(Duration::from_secs(4)).await;
                        Response::new(bytes)
                    }
                    _ => Response::new(bytes),
                }
            }
        },
        server_exit,
    ));
    let profile = Profile::create(&temp.path().join("worker"), Backend::Rust).unwrap();
    let worker = Worker::open(
        crate::paths::Store::open(profile).unwrap(),
        Config {
            python: PathBuf::new(),
            python_root: PathBuf::new(),
            app_version: "https-fixture".into(),
            policy: Policy {
                only_idle: false,
                only_ac: false,
                pause_on_games: false,
                pause_on_local_ai: false,
                ..Policy::default()
            },
            capacity: Resources {
                traffic_bytes: 80 << 20,
                ..Resources::default()
            },
            disk_available_bytes: 64 << 20,
            fusion_opt_in: false,
            fusion_model: None,
            evaluation_model: None,
            evaluation_delivery_opt_in: false,
            storage_opt_in: false,
            data_path_bps: None,
            transfer_mode: TransferMode::Auto,
            unix_guard: None,
        },
        Enrollment {
            origin,
            pin,
            device,
            key_digest: keys.identity().digest(),
            coordinator_key: coordinator_public,
            project: "proj-000000000001".into(),
        },
        keys,
    )
    .await
    .unwrap();
    worker.enable_locally(true);
    worker.state.lock().unwrap().governor.set_online(true);
    worker.install_sensors(Sensors {
        ram_available_bytes: Some(8 << 30),
        ram_observed_at: Some(wall_ms()),
        on_battery: Some(false),
        ..Sensors::default()
    });
    let used = || {
        worker
            .store
            .traffic_used(Timestamp::try_from(wall_ms()).unwrap())
    };
    let run = async |name: &'static str,
                     stop: &CancellationToken,
                     check: &dyn Fn() -> Result<Duration>| {
        worker
            .receive_artifact(layout.clone(), name, size, stop, check, move |part| {
                format!("/v2/fixture/{name}/{}", part.sha256)
            })
            .await
    };
    let stop = CancellationToken::new();
    let end = Instant::now() + Duration::from_secs(6);
    let file = run("retry", &stop, &|| authority(end))
        .await
        .unwrap_or_else(|error| {
            let seen: Vec<_> = received
                .lock()
                .unwrap()
                .iter()
                .map(|(mode, _)| mode.clone())
                .collect();
            panic!(
                "signed retry failed after {seen:?}, data observation: {:?}, {error:?}",
                worker.remote.data.observation()
            );
        });
    assert_eq!(sha256_reader(file).unwrap(), layout.sha256);
    assert_eq!(used().await.unwrap(), 2 * size);
    let ledger = received.lock().unwrap().clone();
    assert_eq!(ledger.len(), 2);
    assert_ne!(ledger[0].1, ledger[1].1);
    let file = run("retry", &stop, &|| authority(end)).await.unwrap();
    assert_eq!(sha256_reader(file).unwrap(), layout.sha256);
    assert_eq!(received.lock().unwrap().len(), 2);
    assert_eq!(used().await.unwrap(), 2 * size);

    let calls = Cell::new(0);
    let full = RefCell::new(None);
    let stopped = CancellationToken::new();
    let end = Instant::now() + Duration::from_secs(5);
    let blocked = || {
        calls.set(calls.get() + 1);
        if calls.get() == 4 {
            // The GET charge is durable and owns a compensation slot here.
            full.replace(Some(hold_writer(&worker, true)));
            stopped.cancel();
        }
        authority(end)
    };
    assert!(run("before-dispatch", &stopped, &blocked).await.is_err());
    let (release, tickets) = full
        .into_inner()
        .expect("writer queue filled before dispatch");
    release.send(()).unwrap();
    for ticket in tickets {
        ticket.resolve().await.unwrap();
    }
    assert_eq!(used().await.unwrap(), 2 * size);
    assert_eq!(received.lock().unwrap().len(), 2);

    let (release, tickets) = hold_writer(&worker, false);
    let cutoff = Instant::now() + Duration::from_millis(150);
    assert_eq!(
        run("waiting", &stop, &|| authority(cutoff))
            .await
            .unwrap_err()
            .code(),
        "LEASE_EXPIRED"
    );
    release.send(()).unwrap();
    for ticket in tickets {
        ticket.resolve().await.unwrap();
    }
    assert_eq!(used().await.unwrap(), 2 * size);
    assert_eq!(received.lock().unwrap().len(), 2);

    let cancelling = CancellationToken::new();
    let peer = async {
        timeout(Duration::from_secs(3), async {
            while received.lock().unwrap().len() < 3 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        cancelling.cancel();
    };
    let cutoff = Instant::now() + Duration::from_secs(5);
    let live = || authority(cutoff);
    let (cancelled, ()) = tokio::join!(run("cancel", &cancelling, &live), peer);
    assert!(cancelled.is_err());
    assert_eq!(used().await.unwrap(), 3 * size);

    let cutoff = Instant::now() + Duration::from_millis(550);
    let seen_progress = async {
        loop {
            let (active, bytes) = worker.remote.receive_body_progress();
            if active && bytes > 0 {
                return true;
            }
            if Instant::now() >= cutoff {
                return false;
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    let live = || authority(cutoff);
    let (expired, progressed) = tokio::join!(run("reading", &stop, &live), seen_progress);
    assert_eq!(expired.unwrap_err().code(), "LEASE_EXPIRED");
    assert!(
        progressed,
        "the signed response had body progress before expiry"
    );
    assert_eq!(used().await.unwrap(), 4 * size);

    busy_attempts.store(0, Ordering::Relaxed);
    let cutoff = Instant::now() + Duration::from_millis(300);
    assert_eq!(
        run("deadline", &stop, &|| authority(cutoff))
            .await
            .unwrap_err()
            .code(),
        "LEASE_EXPIRED"
    );
    assert_eq!(received.lock().unwrap().len(), 5);
    assert_eq!(used().await.unwrap(), 5 * size);

    exit.cancel();
    task.await.unwrap().unwrap();
}
