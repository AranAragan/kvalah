use super::{
    App, hex,
    offload_executor::{Executor, Work},
    random,
};
use kvalah_offload::{
    Error, Request,
    delegation::{Failure, Result},
    ipc::{self, First, Message, Method, Scope},
    queue::Subscriber,
};
use kvalah_platform::{SharedListener, SharedServerStream};
use serde_json::{Value, json};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncBufRead, AsyncWrite, BufReader},
    sync::{Semaphore, mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const HELLO_TIMEOUT: Duration = Duration::from_secs(3);
const IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ID: u64 = (1 << 53) - 1;

pub(super) fn enabled() -> bool {
    std::env::var("KVALAH_NATIVE_OFFLOAD_IPC").ok().as_deref() == Some("1")
}

struct Authority {
    workspace: Zeroizing<String>,
    device: Zeroizing<String>,
}

impl Authority {
    fn check(&self, hello: First, binding: &str) -> Option<Scope> {
        let First::Hello {
            protocol,
            token,
            scope,
            workspace,
        } = hello
        else {
            return None;
        };
        let token = Zeroizing::new(token);
        let expected = match scope {
            Scope::Workspace if workspace.as_deref() == Some(binding) => &self.workspace,
            Scope::Device if workspace.is_none() => &self.device,
            _ => return None,
        };
        (protocol == ipc::PROTOCOL && bool::from(token.as_bytes().ct_eq(expected.as_bytes())))
            .then_some(scope)
    }
}

pub(super) struct Server {
    listener: SharedListener,
    authority: Arc<Authority>,
    pub(super) executor: Arc<Executor>,
}

impl Server {
    pub(super) fn bind(offload_enabled: bool) -> io::Result<Option<Self>> {
        if !enabled() {
            return Ok(None);
        }
        if !offload_enabled {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Offload IPC requires native Offload",
            ));
        }
        let listener = SharedListener::bind()?;
        if listener.path.to_str().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Offload IPC path is not Unicode",
            ));
        }
        Ok(Some(Self {
            listener,
            authority: Arc::new(Authority {
                workspace: Zeroizing::new(hex(&random::<24>()?)),
                device: Zeroizing::new(hex(&random::<24>()?)),
            }),
            executor: Arc::new(Executor::new()),
        }))
    }

    // Delivered over the existing private Desktop parent pipe, not over HTTP.
    pub(super) fn connection_details(&self, binding: &str) -> Value {
        json!({
            "protocol":ipc::PROTOCOL,
            "endpoint":self.listener.path,
            "workspaceToken":self.authority.workspace.as_str(),
            "workspaceBinding":binding,
            "deviceToken":self.authority.device.as_str(),
        })
    }

    pub(super) async fn run(self, app: Arc<App>) -> io::Result<()> {
        let executor = self.executor.clone();
        let listening = async {
            let result = self.accept(app.clone()).await;
            if result.is_err() {
                app.shutdown.cancel();
            }
            result
        };
        let scheduling = async {
            let result = executor.run(app.clone()).await;
            if result.is_err() {
                app.shutdown.cancel();
            }
            result
        };
        let (listener, scheduler) = tokio::join!(listening, scheduling);
        listener.and(scheduler)
    }

    async fn accept(mut self, app: Arc<App>) -> io::Result<()> {
        let next_client = AtomicU64::new(1);
        let connections = Arc::new(Semaphore::new(ipc::CONNECTION_LIMIT));
        let mut peers = JoinSet::new();
        let result = loop {
            tokio::select! {
                biased;
                () = app.shutdown.cancelled() => break Ok(()),
                _ = peers.join_next(), if !peers.is_empty() => {},
                accepted = self.listener.accept() => {
                    let stream = match accepted {
                        Ok(stream) => stream,
                        Err(error) => break Err(error),
                    };
                    let Ok(permit) = connections.clone().try_acquire_owned() else { continue };
                    let client = next_client.fetch_add(1, Ordering::Relaxed);
                    if client > MAX_ID {
                        break Err(io::Error::other("Offload client identities exhausted"));
                    }
                    let peer = Peer { app: app.clone(), client, executor: self.executor.clone() };
                    let authority = self.authority.clone();
                    peers.spawn(async move {
                        let _permit = permit;
                        let _ = peer.connect(stream, &authority).await;
                    });
                }
            }
        };
        if result.is_err() {
            app.shutdown.cancel();
        }
        while peers.join_next().await.is_some() {}
        result
    }
}

struct Reservation {
    id: u64,
    release: CancellationToken,
    ended: oneshot::Receiver<Result<Value>>,
}

struct Peer {
    app: Arc<App>,
    client: u64,
    executor: Arc<Executor>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.executor.disconnect(self.client);
    }
}

impl Peer {
    async fn connect(&self, stream: SharedServerStream, authority: &Authority) -> io::Result<()> {
        let (input, mut output) = tokio::io::split(stream);
        let mut input = BufReader::new(input);
        let binding = &self
            .app
            .offload
            .as_ref()
            .ok_or(io::ErrorKind::PermissionDenied)?
            .binding;
        let scope = tokio::time::timeout(HELLO_TIMEOUT, async {
            let denied = io::ErrorKind::PermissionDenied;
            match ipc::read(&mut input, 4096).await?.ok_or(denied)? {
                First::Challenge { protocol, nonce } if protocol == ipc::PROTOCOL => {
                    let exchange = ipc::Exchange {
                        workspace: binding,
                        pid: std::process::id(),
                        client: self.client,
                        request: nonce,
                        reply: ipc::nonce()?,
                    };
                    let reply = ipc::ChallengeReply {
                        nonce: exchange.reply,
                        client: self.client,
                        proof: exchange.sign(&authority.workspace, ipc::Role::Server),
                    };
                    ipc::write(&mut output, &reply, 4096).await?;
                    let response = ipc::read::<ipc::Response>(&mut input, 4096)
                        .await?
                        .ok_or(denied)?;
                    exchange.check(&authority.workspace, ipc::Role::Client, &response.proof)?;
                    Ok::<_, io::Error>(Scope::Workspace)
                }
                // Legacy bearer clients are confined to the disposable
                // preview protocol. Local and registered workspaces require
                // the mutually authenticated nonce exchange above.
                hello if !self.app.local_workspace && !self.app.registered_workspace => {
                    authority.check(hello, binding).ok_or_else(|| denied.into())
                }
                _ => Err(denied.into()),
            }
        })
        .await??;
        write(&mut output, &json!({"type":"welcome","protocol":ipc::PROTOCOL,
            "clientId":self.client,"scope":scope,"limits":{"frameBytes":ipc::REQUEST_BYTES,"connections":ipc::CONNECTION_LIMIT}})).await?;
        let (send, mut receive) = mpsc::channel(4);
        let closed = self.app.shutdown.child_token();
        let reader = self.read(&mut input, scope, send, &closed);
        let writer = async {
            while let Some(message) = receive.recv().await {
                write(&mut output, &message).await?;
            }
            Ok(())
        };
        let outcome = tokio::select! {
            () = closed.cancelled() => Ok(()),
            result = reader => result,
            result = writer => result,
        };
        closed.cancel();
        outcome
    }

    async fn read(
        &self,
        reader: &mut (impl AsyncBufRead + Unpin),
        scope: Scope,
        output: mpsc::Sender<Value>,
        closed: &CancellationToken,
    ) -> io::Result<()> {
        let mut last_id = None;
        let mut reservation = None;
        while let Some(message) =
            tokio::time::timeout(IDLE_TIMEOUT, ipc::read(reader, ipc::REQUEST_BYTES)).await??
        {
            match message {
                Message::Cancel { id } => self.executor.cancel(self.subscriber(id)),
                Message::Call {
                    id,
                    method,
                    args,
                    timeout_ms,
                    background,
                } => {
                    if last_id.is_some_and(|last| id <= last) || id > MAX_ID {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid IPC request order",
                        ));
                    }
                    last_id = Some(id);
                    let timeout = Duration::from_millis(timeout_ms);
                    if !(100..=600_000).contains(&timeout_ms) || !args.is_object() {
                        send(&output, closed, reply(id, Err(Failure::InvalidTask)));
                        continue;
                    }
                    if matches!(method, Method::Status | Method::Metrics) {
                        let value = if args.as_object().is_some_and(|args| args.is_empty()) {
                            self.status(method, scope)
                        } else {
                            Err(Failure::InvalidTask)
                        };
                        send(&output, closed, reply(id, value));
                        continue;
                    }
                    if scope == Scope::Device && matches!(method, Method::Lease | Method::Release) {
                        self.device_lease(
                            id,
                            method,
                            &args,
                            timeout,
                            (&output, closed),
                            &mut reservation,
                        );
                        continue;
                    }
                    let work = match (scope, method) {
                        (Scope::Workspace, Method::Compute) => Request::parse(args)
                            .map(|request| (Work::Compute(request), None))
                            .map_err(Failure::from),
                        (Scope::Workspace, Method::Delegate) => Work::model(&self.app, args),
                        _ => Err(Failure::from(Error::DeniedPath)),
                    };
                    match work.and_then(|(work, key)| {
                        self.executor
                            .submit(self.subscriber(id), work, key, timeout, background)
                    }) {
                        Ok(ticket) => {
                            let output = output.clone();
                            let closed = closed.clone();
                            tokio::spawn(async move {
                                send(&output, &closed, reply(id, ticket.result().await));
                            });
                        }
                        Err(error) => send(&output, closed, reply(id, Err(error))),
                    }
                }
            }
        }
        Ok(())
    }

    fn device_lease(
        &self,
        id: u64,
        method: Method,
        args: &Value,
        timeout: Duration,
        channel: (&mpsc::Sender<Value>, &CancellationToken),
        reservation: &mut Option<Reservation>,
    ) {
        let (output, closed) = channel;
        if method == Method::Release {
            let lease_id = args["lease"].as_u64();
            if args.as_object().is_some_and(|fields| fields.len() == 1)
                && reservation
                    .as_ref()
                    .is_some_and(|item| Some(item.id) == lease_id)
            {
                let item = reservation.take().expect("matching reservation");
                item.release.cancel();
                let output = output.clone();
                let closed = closed.clone();
                tokio::spawn(async move {
                    let result = item.ended.await.unwrap_or(Err(Failure::ResourceDenied));
                    send(&output, &closed, reply(id, result));
                });
            } else {
                send(
                    output,
                    closed,
                    reply(id, Err(Failure::from(Error::DeniedPath))),
                );
            }
            return;
        }

        if reservation.as_mut().is_some_and(|item| {
            !matches!(
                item.ended.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            )
        }) {
            *reservation = None;
        }
        if reservation.is_some() {
            send(output, closed, reply(id, Err(Failure::ResourceBusy)));
            return;
        }
        let Some(ttl) = args["ttlMs"]
            .as_u64()
            .filter(|ttl| (100..=60_000).contains(ttl))
            .filter(|_| args.as_object().is_some_and(|fields| fields.len() == 1))
        else {
            send(output, closed, reply(id, Err(Failure::InvalidTask)));
            return;
        };

        let (issued, granted) = oneshot::channel();
        let (done, ended) = oneshot::channel();
        let release = closed.child_token();
        let work = Work::Reserve {
            ttl: Duration::from_millis(ttl),
            release: release.clone(),
            issued,
        };
        let ticket = match self
            .executor
            .submit(self.subscriber(id), work, None, timeout, false)
        {
            Ok(ticket) => ticket,
            Err(error) => {
                send(output, closed, reply(id, Err(error)));
                return;
            }
        };
        *reservation = Some(Reservation { id, release, ended });
        let output = output.clone();
        let closed = closed.clone();
        tokio::spawn(async move {
            let mut finished = std::pin::pin!(ticket.result());
            let result = tokio::select! {
                biased;
                result = &mut finished => {
                    let immediate = result.clone().and(Err(Error::Deadline.into()));
                    send(&output, &closed, reply(id, immediate));
                    result
                }
                acquired = granted => {
                    if acquired.is_ok() && !closed.is_cancelled() {
                        send(&output, &closed, reply(id, Ok(json!({"lease":id,"ttlMs":ttl}))));
                        finished.await
                    } else {
                        let result = finished.await;
                        send(&output, &closed, reply(id, result.clone()));
                        result
                    }
                }
            };
            let _ = done.send(result);
        });
    }

    fn status(&self, method: Method, scope: Scope) -> Result<Value> {
        let metrics = self.executor.metrics()?;
        if method == Method::Metrics {
            return Ok(metrics);
        }
        let mut status = json!({"protocol":ipc::PROTOCOL,"scope":scope,"service":metrics});
        if scope == Scope::Workspace {
            status["operations"] = json!(kvalah_offload::OPERATIONS);
            status["analysisCache"] = json!(
                self.app
                    .offload
                    .as_ref()
                    .and_then(|offload| offload.workspace.analysis_cache_stats())
            );
        }
        Ok(status)
    }

    fn subscriber(&self, request: u64) -> Subscriber {
        Subscriber {
            client: self.client,
            request,
        }
    }
}

fn send(output: &mpsc::Sender<Value>, closed: &CancellationToken, message: Value) {
    if output.try_send(message).is_err() {
        closed.cancel();
    }
}

fn reply(id: u64, result: Result<Value>) -> Value {
    match result {
        Ok(value) => json!({"type":"result","id":id,"ok":true,"result":value}),
        Err(error) => {
            json!({"type":"result","id":id,"ok":false,"error":{"code":error.code(),"message":error.message()}})
        }
    }
}

async fn write(writer: &mut (impl AsyncWrite + Unpin), message: &Value) -> io::Result<()> {
    tokio::time::timeout(
        WRITE_TIMEOUT,
        ipc::write(writer, message, ipc::RESPONSE_BYTES),
    )
    .await?
}
