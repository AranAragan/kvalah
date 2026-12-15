use super::{
    Dispatch, DispatchEvidence, Endpoint, Kind, Provider, llama_slots_idle, ollama_models,
};
use crate::{Failure, Invocation};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Frame, Incoming},
};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{net::TcpListener, sync::mpsc};
use tokio_util::sync::CancellationToken;

type Body = UnsyncBoxBody<Bytes, Infallible>;

async fn fixture<F, Fut>(handler: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response<Body>> + Send + 'static,
{
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handler = Arc::new(handler);
    let job = tokio::spawn(async move {
        let mut children = tokio::task::JoinSet::new();
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let handler = handler.clone();
            children.spawn(async move {
                let service = hyper::service::service_fn(|req| async {
                    Ok::<_, Infallible>(handler(req).await)
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(socket), service)
                    .await;
            });
            while children.try_join_next().is_some() {}
        }
    });
    (base, job)
}

fn input() -> Value {
    json!({"model":"fixture","messages":[{"role":"user","content":"test"}],
       "options":{"context":4096,"maxTokens":16,"temperature":0}})
}

fn provider(kind: Kind, base: String, peer: bool) -> Provider {
    Provider::open(Endpoint {
        kind,
        base,
        api_key: String::new(),
        peer_token: if peer {
            "fixture credential".into()
        } else {
            String::new()
        },
        local_only: !peer,
    })
    .unwrap()
}

fn full(status: StatusCode, text: &'static str) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(Full::new(Bytes::from_static(text.as_bytes())).boxed_unsync())
        .unwrap()
}

#[tokio::test]
async fn compatibility_retry_and_forwarded_peer_budget_keep_one_native_deadline() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let sampled = Arc::new(Mutex::new(Vec::<u64>::new()));
    let (url, job) = fixture({
        let attempts = attempts.clone();
        let sampled = sampled.clone();
        move |req| {
            let sampled = sampled.clone();
            let attempt = attempts.fetch_add(1, Ordering::Relaxed);
            async move {
                let remaining = req.headers()["x-kvalah-model-budget-ms"]
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap();
                sampled.lock().unwrap().push(remaining);
                if attempt == 0 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    full(StatusCode::BAD_REQUEST, "unsupported stream_options")
                } else {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    full(StatusCode::OK, "data: [DONE]\n\n")
                }
            }
        }
    })
    .await;
    let client = provider(Kind::Openai, url, true);
    let (send, _receive) = mpsc::channel(4);
    let result = client
        .generate_in(
            &input(),
            Invocation::with_window(Duration::from_millis(900), CancellationToken::new()),
            send,
            &mut Dispatch::Unsent,
            None,
        )
        .await;
    assert_eq!(result, Err(Failure::ModelTimeout));
    let budgets = sampled.lock().unwrap();
    assert_eq!(budgets.len(), 2);
    assert!(budgets[1] + 50 < budgets[0] && budgets[0] <= 900);
    job.abort();
}

#[tokio::test]
async fn pauses_between_tokens_use_the_original_native_deadline() {
    let (url, job) = fixture(|_| async {
        let stream = futures_util::stream::unfold(0, |i| async move {
            match i {
                0 => Some((
                    Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                        b"{\"message\":{\"content\":\"first\"}}\n",
                    ))),
                    1,
                )),
                1 => {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    Some((Ok(Frame::data(Bytes::from_static(b"{\"done\":true}\n"))), 2))
                }
                _ => None,
            }
        });
        Response::new(StreamBody::new(stream).boxed_unsync())
    })
    .await;
    let client = provider(Kind::Ollama, url, false);
    let (send, mut receive) = mpsc::channel(4);
    let result = client
        .generate_in(
            &input(),
            Invocation::with_window(Duration::from_millis(800), CancellationToken::new()),
            send,
            &mut Dispatch::Unsent,
            None,
        )
        .await;
    assert_eq!(result, Err(Failure::ModelTimeout));
    assert_eq!(receive.recv().await.unwrap()["text"], "first");
    assert!(receive.recv().await.is_none());
    job.abort();
}

#[tokio::test]
async fn local_openai_retry_preserves_its_original_timer() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let (url, job) = fixture({
        let attempts = attempts.clone();
        move |_| {
            let attempt = attempts.fetch_add(1, Ordering::Relaxed);
            async move {
                tokio::time::sleep(Duration::from_millis(if attempt == 0 { 100 } else { 1200 }))
                    .await;
                if attempt == 0 {
                    full(StatusCode::BAD_REQUEST, "response_format unsupported")
                } else {
                    full(StatusCode::OK, "data: [DONE]\n\n")
                }
            }
        }
    })
    .await;
    let client = provider(Kind::Openai, url, false);
    let (send, _receive) = mpsc::channel(4);
    let result = client
        .generate_in(
            &input(),
            Invocation::with_window(Duration::from_millis(800), CancellationToken::new()),
            send,
            &mut Dispatch::Unsent,
            None,
        )
        .await;
    assert_eq!(result, Err(Failure::ModelTimeout));
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
    job.abort();
}

#[test]
fn malformed_health_and_partial_slot_reports_do_not_prove_quiescence() {
    for data in [json!({}), json!({"models":{}}), json!({"models":[{}]})] {
        assert!(ollama_models(&data).is_err());
    }
    assert!(ollama_models(&json!({"models":[]})).unwrap().is_empty());
    assert_eq!(
        ollama_models(&json!({"models":[{"name":"resident"}]}))
            .unwrap()
            .len(),
        1
    );
    let properties = json!({"total_slots":2});
    for slots in [
        json!({}),
        json!([{"id":0,"is_processing":false}]),
        json!([{"id":0,"is_processing":false},{"id":0,"is_processing":false}]),
        json!([{"id":0,"is_processing":false},{"id":1}]),
        json!([{"id":0,"is_processing":false},{"id":1,"is_processing":true}]),
    ] {
        assert!(!llama_slots_idle(&properties, &slots));
    }
    assert!(llama_slots_idle(
        &properties,
        &json!([
            {"id":0,"is_processing":false},{"id":1,"is_processing":false}
        ])
    ));
}

#[tokio::test]
async fn cancellation_before_dispatch_and_after_terminal_have_distinct_ownership() {
    let requests = Arc::new(AtomicUsize::new(0));
    let (url, job) = fixture({
        let requests = requests.clone();
        move |_| {
            requests.fetch_add(1, Ordering::Relaxed);
            async { full(StatusCode::OK, "{\"done\":true}\n") }
        }
    })
    .await;
    let client = provider(Kind::Ollama, url, false);
    let stop = CancellationToken::new();
    stop.cancel();
    let (send, _receive) = mpsc::channel(1);
    let mut dispatch = Dispatch::Unsent;
    assert_eq!(
        client
            .generate_tracked(&input(), stop, send.clone(), &mut dispatch, None)
            .await,
        Err(Failure::ModelCancelled)
    );
    assert!(dispatch == Dispatch::Unsent);
    assert_eq!(requests.load(Ordering::Relaxed), 0);

    // Full output queue, followed by cancellation, must not obscure the
    // already-decoded terminal frame from the provider.
    send.try_send(json!({})).unwrap();
    let stop = CancellationToken::new();
    let driver = async {
        while requests.load(Ordering::Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.cancel();
    };
    let input = input();
    let (result, ()) = tokio::join!(
        client.generate_tracked(&input, stop.clone(), send, &mut dispatch, None,),
        driver
    );
    assert_eq!(result, Err(Failure::ModelCancelled));
    assert!(dispatch == Dispatch::Terminal);
    job.abort();
}

#[tokio::test]
async fn dispatch_intent_precedes_post_and_a_role_frame_does_not_prove_execution() {
    let saved = Arc::new(Mutex::new(Vec::new()));
    let accepted = Arc::new(tokio::sync::Notify::new());
    let (url, server) = fixture({
        let saved = saved.clone();
        let accepted = accepted.clone();
        move |_| {
            assert!(matches!(
                saved.lock().unwrap().as_slice(),
                [DispatchEvidence::Intent(_)]
            ));
            accepted.notify_one();
            async {
                let frame = Ok::<_, Infallible>(Frame::data(Bytes::from_static(
                    b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
                )));
                let stream = futures_util::stream::once(async { frame });
                let stream =
                    futures_util::StreamExt::chain(stream, futures_util::stream::pending());
                Response::new(StreamBody::new(stream).boxed_unsync())
            }
        }
    })
    .await;
    let provider = provider(Kind::Openai, url, false);
    let stop = CancellationToken::new();
    let (send, mut receive) = mpsc::channel(1);
    let mut dispatch = Dispatch::Unsent;
    let mut persist = |phase| {
        saved.lock().unwrap().push(phase);
        Ok(())
    };
    let input = input();
    let (result, ()) = tokio::join!(
        provider.generate_tracked(
            &input,
            stop.clone(),
            send,
            &mut dispatch,
            Some(&mut persist)
        ),
        async {
            tokio::time::timeout(Duration::from_secs(2), accepted.notified())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            stop.cancel();
        }
    );
    assert_eq!(result, Err(Failure::ModelCancelled));
    assert_eq!(dispatch, Dispatch::Unconfirmed);
    assert!(receive.try_recv().is_err());
    assert!(
        matches!(saved.lock().unwrap().as_slice(), [DispatchEvidence::Intent(intent),DispatchEvidence::Accepted(accepted)]
            if intent == accepted && intent.instance.is_none())
    );
    server.abort();
}

#[tokio::test]
async fn an_ambiguous_400_mentioning_stream_options_never_retries_dispatch() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let (url, server) = fixture({
        let attempts = attempts.clone();
        move |_| {
            attempts.fetch_add(1, Ordering::Relaxed);
            async {
                full(
                    StatusCode::BAD_REQUEST,
                    "execution failed after receiving stream_options",
                )
            }
        }
    })
    .await;
    let (send, _) = mpsc::channel(1);
    let mut dispatch = Dispatch::Unsent;
    let result = provider(Kind::Openai, url, false)
        .generate_tracked(
            &input(),
            CancellationToken::new(),
            send,
            &mut dispatch,
            None,
        )
        .await;
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    assert_eq!(result, Err(Failure::ModelProviderError));
    assert_eq!(dispatch, Dispatch::Unconfirmed);
    server.abort();
}

#[cfg(any(windows, target_os = "macos"))]
#[tokio::test]
async fn bound_http_requires_the_connected_process_instance_before_dispatch() {
    use super::{LocalExecution, dispatch};
    use std::net::SocketAddrV4;
    let requests = Arc::new(AtomicUsize::new(0));
    let (url, server) = fixture({
        let requests = requests.clone();
        move |_| {
            requests.fetch_add(1, Ordering::Relaxed);
            async { full(StatusCode::OK, "fixture") }
        }
    })
    .await;
    let address: SocketAddrV4 = url.trim_start_matches("http://").parse().unwrap();
    let owner = kvalah_platform::local_listener(address).unwrap().unwrap();
    let instance = LocalExecution {
        address,
        pid: owner.pid,
        created: owner.created,
        kind: Kind::Openai,
    };
    let post = || {
        reqwest::Client::new()
            .post(&url)
            .json(&input())
            .build()
            .unwrap()
    };
    let headers = hyper::HeaderMap::new();
    let replaced = LocalExecution {
        created: owner.created + 1,
        ..instance
    };
    assert!(matches!(
        dispatch::bound(post(), &headers, replaced, || panic!("replaced instance")).await,
        Err(Failure::ModelConnectionLost)
    ));
    assert_eq!(requests.load(Ordering::Relaxed), 0);
    let mut response = dispatch::bound(post(), &headers, instance, || {
        assert_eq!(requests.load(Ordering::Relaxed), 0);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(response.chunk().await.unwrap().unwrap(), "fixture");
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    server.abort();
}
