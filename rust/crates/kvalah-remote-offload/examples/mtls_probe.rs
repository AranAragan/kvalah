//! Loopback only. Three ephemeral certificates via stdin from the QA launcher.
//! Exercise transport identity before dispatch, with no compute admission.
use ed25519_dalek::SigningKey;
use kvalah_protocol::hash::sha256;
use kvalah_remote_offload::{SignerId, channel::Enrollment};
use kvalah_transport::{
    CancellationToken, Channel, Client, Limits, RequestBody,
    server::{LocalServer, VerifiedClient},
};
use std::{
    io::Read,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::net::TcpListener;

fn frame() -> Vec<u8> {
    let mut n = [0; 4];
    std::io::stdin().read_exact(&mut n).unwrap();
    let n = u32::from_be_bytes(n) as usize;
    assert!((1..=8192).contains(&n));
    let mut bytes = vec![0; n];
    std::io::stdin().read_exact(&mut bytes).unwrap();
    bytes
}
fn key() -> rustls::pki_types::PrivateKeyDer<'static> {
    rustls::pki_types::PrivatePkcs8KeyDer::from(frame()).into()
}
fn signer() -> SignerId {
    let mut b = [0; 32];
    getrandom::fill(&mut b).unwrap();
    SignerId::new(SigningKey::from_bytes(&b)).unwrap()
}
async fn request(c: &Arc<Client>) -> bool {
    let r = hyper::Request::post("/v2/offload/1/challenge")
        .body(RequestBody::bytes(vec![]))
        .unwrap();
    c.request(
        Channel::Control,
        r,
        &mut Vec::new(),
        &CancellationToken::new(),
    )
    .await
    .is_ok_and(|r| r.status == 200)
}
#[tokio::main]
async fn main() {
    let bind = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let endpoint = format!("https://{}", bind.local_addr().unwrap());
    let cert = frame();
    let server_pin = sha256(&cert).to_string();
    let server_key = key();
    let leaf = frame();
    let client_pin = kvalah_transport::parse_certificate_pin(&sha256(&leaf).to_string()).unwrap();
    let client_key = key();
    let server = LocalServer::new_mutual(
        bind,
        cert.into(),
        server_key,
        Limits::default(),
        std::net::Ipv4Addr::LOCALHOST,
        client_pin,
    )
    .unwrap();
    let identity = signer();
    let other = signer();
    let enrolled = Enrollment::new(identity.identity(), client_pin, CancellationToken::new());
    let revoke = enrolled.clone();
    let count = Arc::new(AtomicUsize::new(0));
    let observed = count.clone();
    let stop = CancellationToken::new();
    let handle = tokio::spawn(server.serve(
        move |req| {
            observed.fetch_add(1, Ordering::Relaxed);
            let allowed = req
                .extensions()
                .get::<VerifiedClient>()
                .is_some_and(|x| x.matches(&client_pin))
                && enrolled.allows(&req, identity.identity())
                && !enrolled.allows(&req, other.identity());
            async move {
                hyper::Response::builder()
                    .status(if allowed { 200 } else { 403 })
                    .body(bytes::Bytes::new())
                    .unwrap()
            }
        },
        stop.clone(),
    ));
    let client = |pin: &str, leaf: Vec<u8>, key| {
        Client::new_mutual(&endpoint, pin, Limits::default(), None, leaf.into(), key).unwrap()
    };
    let valid = client(&server_pin, leaf.clone(), client_key.clone_key());
    let missing = Client::new(&endpoint, &server_pin, Limits::default()).unwrap();
    let unregistered = client(&server_pin, frame(), key());
    let wrong_pin = client(&"0".repeat(64), leaf.clone(), client_key.clone_key());
    for c in [&missing, &unregistered, &wrong_pin] {
        assert!(!request(c).await);
    }
    assert_eq!(count.load(Ordering::Relaxed), 0);
    assert!(request(&valid).await);
    valid.close();
    let next = client(&server_pin, leaf, client_key);
    assert!(request(&next).await);
    revoke.revoke();
    assert!(!request(&next).await);
    assert_eq!(count.load(Ordering::Relaxed), 3);
    next.close();
    stop.cancel();
    handle.await.unwrap().unwrap();
    println!(
        "mutual TLS pinned loopback: unauthorized pre-handler 3, accepted 2, revoked 1, foreign signer rejected"
    );
}
