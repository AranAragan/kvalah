use http_body_util::BodyExt;
use hyper::{StatusCode, body::Frame, header};
use kvalah_inference::{
    lan::{Announcement, Discovery, Link, LinkType, Modes},
    peer::{
        PeerClient, PeerConfig, PeerFuture, PeerIdentity, PeerListener, PeerProvider, PeerService,
        PeerWorkloads, TunnelClient, WorkloadRequest, response,
    },
    peer_proxy::{AcquirePermit, LoopbackProxy, Permit},
};
use serde_json::{Value, json};
use std::{
    fs,
    future::Future,
    io,
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::Semaphore,
};
use tokio_util::sync::CancellationToken;

fn local(port: u16) -> SocketAddr {
    (Ipv4Addr::LOCALHOST, port).into()
}

#[tokio::test]
async fn listener_skips_disappeared_interface_and_keeps_working_endpoints() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    let service = start(
        temp.path(),
        Arc::new(Workloads {
            rpc: None,
            local: None,
            acquire: None,
        }),
        false,
        false,
    );
    let probe = TcpListener::bind(local(0)).await.unwrap();
    let local_endpoint = probe.local_addr().unwrap();
    let missing = SocketAddr::from((Ipv4Addr::new(10, 254, 253, 252), local_endpoint.port()));
    assert_eq!(
        TcpListener::bind(missing).await.unwrap_err().kind(),
        io::ErrorKind::AddrNotAvailable
    );
    let error = PeerListener::bind(&[missing], service.clone(), CancellationToken::new())
        .await
        .err()
        .expect("sharing must fail when there is no live interface");
    assert_eq!(error.kind(), io::ErrorKind::AddrNotAvailable);
    let mut listener = PeerListener::bind(&[missing, local(0)], service, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(listener.endpoints().len(), 1);
    assert!(listener.endpoints()[0].ip().is_loopback());
    drop(probe);
    listener.add(&[missing, local_endpoint]).await.unwrap();
    assert!(listener.endpoints().contains(&local_endpoint));
    assert!(!listener.endpoints().contains(&missing));
    listener.close().await.unwrap();
}

fn peer_identity(id: &str) -> PeerIdentity {
    PeerIdentity {
        id: id.into(),
        name: format!("Тест {id}"),
        version: "0.0.1-test".into(),
        platform: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
    }
}

async fn until(predicate: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while !predicate() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_discovery_uses_legacy_udp_frames_in_both_directions() {
    let cancel = CancellationToken::new();
    let native = Discovery::bind("rust-fixture".into(), local(0), cancel.clone()).unwrap();
    let legacy = UdpSocket::bind(local(0)).await.unwrap();
    let wire = concat!(
        r#"{"kvalah":1,"type":"announce","id":"node-fixture","name":"Тест","port":47317,"version":"fixture","#,
        r#""platform":"win32","modes":{"tasks":true,"rpc":false},"links":[{"a":"192.168.0.17","t":"ethernet"}]}"#,
    );
    legacy
        .send_to(wire.as_bytes(), native.address().unwrap())
        .await
        .unwrap();
    until(|| !native.known().is_empty()).await;
    let observations = native.known();
    let observed = &observations[0];
    assert_eq!(observed.announcement.id, "node-fixture");
    assert_eq!(observed.address, local(47317));
    assert_eq!(
        observed.announcement.links[0],
        Link {
            address: Ipv4Addr::new(192, 168, 0, 17),
            kind: LinkType::Ethernet
        }
    );
    native
        .set_advertisement(Some(Announcement {
            id: "rust-fixture".into(),
            name: "<Rust> 東京".into(),
            port: 47319,
            version: "fixture".into(),
            platform: "rust".into(),
            modes: Modes {
                tasks: true,
                rpc: true,
            },
            links: Vec::new(),
        }))
        .unwrap();
    legacy
        .send_to(
            br#"{"kvalah":1,"type":"probe","id":"node-fixture"}"#,
            native.address().unwrap(),
        )
        .await
        .unwrap();
    let mut buffer = [0; 2048];
    let (n, peer) = tokio::time::timeout(Duration::from_secs(2), legacy.recv_from(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(peer, native.address().unwrap());
    assert_eq!(
        serde_json::from_slice::<Value>(&buffer[..n]).unwrap(),
        json!({
            "kvalah":1,"type":"announce","id":"rust-fixture","name":"Rust 東京","port":47319,
            "version":"fixture","platform":"rust","modes":{"tasks":true,"rpc":true},"links":[]
        })
    );
    native.close().await.unwrap();
}

struct Workloads {
    rpc: Option<SocketAddr>,
    local: Option<LoopbackProxy>,
    acquire: Option<AcquirePermit>,
}
impl PeerWorkloads for Workloads {
    fn runtime_info(&self) -> Value {
        json!({"models":["mock:latest"],"runtimeVerified":true,"links":[]})
    }
    fn activity(&self) -> Value {
        json!({"roles":[]})
    }
    fn rpc_address(&self) -> Option<SocketAddr> {
        self.rpc
    }
    fn proxy(&self, request: WorkloadRequest) -> PeerFuture {
        if let Some(local) = &self.local {
            return local.run(request, self.acquire.clone());
        }
        Box::pin(async move {
            response(
                StatusCode::OK,
                json!({"relative_path":request.path,"admitted":request.generation}),
            )
        })
    }
}

fn start(profile: &Path, workload: Arc<Workloads>, tasks: bool, rpc: bool) -> Arc<PeerService> {
    Arc::new(
        PeerService::open(
            profile,
            peer_identity("worker-fixture"),
            PeerConfig {
                tasks,
                rpc,
                provider: PeerProvider::Ollama,
                response_minutes: 10,
            },
            workload,
        )
        .unwrap(),
    )
}

#[tokio::test]
async fn native_pairing_restores_hash_only_roster_and_routes_compatible_tcp() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    let path = temp.path().join("devices.json");
    fs::write(
        &path,
        br#"{"id":"worker-fixture","name":"fixture","legacy":{"retained":1},"nodes":[]}"#,
    )
    .unwrap();
    let engine = TcpListener::bind(local(0)).await.unwrap();
    let upstream = engine.local_addr().unwrap();
    let echo = tokio::spawn(async move {
        let (mut stream, _) = engine.accept().await.unwrap();
        let mut bytes = [0; 14];
        stream.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"synthetic data");
        stream.write_all(b"engine receipt").await.unwrap();
        stream.shutdown().await.unwrap();
    });
    let workloads = Arc::new(Workloads {
        rpc: Some(upstream),
        local: None,
        acquire: None,
    });
    let cancel = CancellationToken::new();
    let service = start(temp.path(), workloads.clone(), true, true);
    let code = service.pairing_code().unwrap();
    service.configure_share(true, 47317).unwrap();
    let listener = PeerListener::bind(&[local(0)], service.clone(), cancel.clone())
        .await
        .unwrap();
    let address = listener.endpoints()[0];
    let client = PeerClient::new().unwrap();
    let mut wrong = code.clone();
    wrong.replace_range(0..1, if code.starts_with('0') { "1" } else { "0" });
    assert_eq!(
        client
            .pair(address, &peer_identity("host-fixture"), &wrong, None)
            .await
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    let paired = client
        .pair(
            address,
            &peer_identity("host-fixture"),
            &code,
            Some("worker-fixture"),
        )
        .await
        .unwrap();
    assert_eq!(paired.device["id"], "worker-fixture");
    assert_eq!(
        client.info(&paired.peer).await.unwrap()["models"],
        json!(["mock:latest"])
    );
    let disk: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(disk["legacy"]["retained"], 1);
    assert_eq!(
        disk["share"]["hosts"][0]["hash"].as_str().unwrap().len(),
        64
    );
    assert!(!disk.to_string().contains(&paired.peer.token));
    assert!(service.desktop_view().unwrap()["share"]["hosts"][0]["hash"].is_null());
    service.replace_node("peer-fixture",Some(json!({"id":"peer-fixture","kind":"kvalah","token":"synthetic","apiKey":"unpublished"}))).unwrap();
    assert_eq!(service.nodes().unwrap()[0]["token"], "synthetic");
    assert!(service.desktop_view().unwrap()["nodes"][0]["token"].is_null());
    assert_eq!(
        service.desktop_view().unwrap()["nodes"][0]["apiKeySet"],
        true
    );
    listener.close().await.unwrap();
    drop(service);
    let restarted = start(temp.path(), workloads, true, true);
    let listen = PeerListener::bind(&[local(0)], restarted.clone(), cancel.clone())
        .await
        .unwrap();
    let mut peer = paired.peer;
    peer.address = listen.endpoints()[0];
    assert_eq!(client.info(&peer).await.unwrap()["id"], "worker-fixture");
    let transport = TunnelClient::bind(peer.address, peer.token.clone(), cancel)
        .await
        .unwrap();
    let mut connection = TcpStream::connect(transport.address()).await.unwrap();
    connection.write_all(b"synthetic data").await.unwrap();
    let mut bytes = Vec::new();
    connection.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"engine receipt");
    assert_eq!(transport.stats().bytes_up, 14);
    assert_eq!(transport.stats().bytes_down, 14);
    echo.await.unwrap();
    transport.close().await.unwrap();
    client.unpair(&peer).await.unwrap();
    assert!(client.info(&peer).await.is_err());
    listen.close().await.unwrap();
}

struct ObservedPermit(Arc<Semaphore>, Arc<AtomicUsize>);
impl Permit for ObservedPermit {
    fn complete(
        self: Box<Self>,
        dispatch: kvalah_inference::provider::Dispatch,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            self.1.store(
                if dispatch == kvalah_inference::provider::Dispatch::Terminal {
                    1
                } else {
                    2
                },
                Ordering::Release,
            );
            self.0.add_permits(1);
        })
    }
}

#[tokio::test]
async fn native_peer_enforces_budget_after_first_frame_and_reports_real_completion() {
    use hyper::server::conn::http1;
    use hyper_util::rt::TokioIo;
    let upstream = TcpListener::bind(local(0)).await.unwrap();
    let endpoint = format!("http://{}", upstream.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let backend = tokio::spawn({
        let requests = requests.clone();
        async move {
            loop {
                let (socket, _) = upstream.accept().await.unwrap();
                let requests = requests.clone();
                tokio::spawn(async move {
                    let _=http1::Builder::new().serve_connection(TokioIo::new(socket),hyper::service::service_fn(move|request:hyper::Request<hyper::body::Incoming>|{
                        let request_number=requests.fetch_add(1,Ordering::Relaxed);
                        async move {
                            let body=request.into_body().collect().await.unwrap().to_bytes();
                            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["model"],"mock:latest");
                            let (send,receive)=tokio::sync::mpsc::channel(2);
                            send.send(Ok(Frame::data(bytes::Bytes::from_static(b"{\"message\":{\"content\":\"one\"},\"done\":false}\n")))).await.unwrap();
                            if request_number==0{
                                tokio::spawn(async move{send.closed().await;});
                            }else{
                                send.send(Ok(Frame::data(bytes::Bytes::from_static(b"{\"done\":true}\n")))).await.unwrap();
                            }
                            Ok::<_,io::Error>(hyper::Response::new(Frames(receive)))
                        }
                    })).await;
                });
            }
        }
    });
    let resource = Arc::new(Semaphore::new(0));
    let outcome = Arc::new(AtomicUsize::new(0));
    let acquire: AcquirePermit = Arc::new({
        let resource = resource.clone();
        let outcome = outcome.clone();
        move |deadline| {
            assert!(deadline > tokio::time::Instant::now());
            let permit: Box<dyn Permit> =
                Box::new(ObservedPermit(resource.clone(), outcome.clone()));
            Box::pin(async move { Ok(permit) })
        }
    });
    let temp = kvalah_platform::private_tempdir().unwrap();
    let workload = Arc::new(Workloads {
        rpc: None,
        local: Some(
            LoopbackProxy::new(kvalah_inference::provider::Endpoint {
                base: endpoint,
                kind: kvalah_inference::provider::Kind::Openai,
                api_key: String::new(),
                peer_token: String::new(),
                local_only: false,
            })
            .unwrap(),
        ),
        acquire: Some(acquire),
    });
    let listener = PeerListener::bind(
        &[local(0)],
        start(temp.path(), workload, true, false),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let address = listener.endpoints()[0];
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    // Pairing is an ordinary product route. The fixture controls the upstream
    // response duration and never calls an external provider.
    let data: Value =
        serde_json::from_slice(&fs::read(temp.path().join("devices.json")).unwrap()).unwrap();
    let peer = PeerClient::new()
        .unwrap()
        .pair(
            address,
            &peer_identity("host-fixture"),
            data["share"]["code"].as_str().unwrap(),
            None,
        )
        .await
        .unwrap()
        .peer;
    let uri = format!("http://{address}/peer/llm/api/chat");
    for (budget, terminal) in [(400, 2), (1500, 1)] {
        let mut reply = client
            .post(&uri)
            .header("x-kvalah-token", &peer.token)
            .header("x-kvalah-model-budget-ms", budget.to_string())
            .json(&json!({"model":"mock:latest"}))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.headers()[header::CACHE_CONTROL], "no-store");
        let first = reply.chunk().await.unwrap().unwrap();
        assert!(first.windows(3).any(|s| s == b"one"));
        if terminal == 2 {
            assert!(reply.chunk().await.is_err());
        } else {
            let mut complete = first.to_vec();
            while let Some(chunk) = reply.chunk().await.unwrap() {
                complete.extend(chunk);
            }
            assert!(
                complete
                    .windows(b"\"done\":true".len())
                    .any(|s| s == b"\"done\":true")
            );
        }
        let permit = tokio::time::timeout(Duration::from_secs(2), resource.acquire())
            .await
            .unwrap()
            .unwrap();
        permit.forget();
        assert_eq!(outcome.load(Ordering::Acquire), terminal);
    }
    listener.close().await.unwrap();
    backend.abort();
}

struct Frames(tokio::sync::mpsc::Receiver<io::Result<Frame<bytes::Bytes>>>);
impl hyper::body::Body for Frames {
    type Data = bytes::Bytes;
    type Error = io::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<io::Result<Frame<Self::Data>>>> {
        self.0.poll_recv(cx)
    }
}
