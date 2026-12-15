use crate::delegated::wire_failure;
use kvalah_offload::{
    Error, Workspace,
    delegation::{Failure, Result},
    ipc::{self, First, Message, Method},
};
use kvalah_platform::{SharedClientStream, connect_shared};
use serde_json::Value;
use std::{env, path::PathBuf, time::Duration};
use tokio::{io::BufStream, sync::Mutex};
use zeroize::Zeroizing;

pub(crate) struct LocalClient {
    endpoint: PathBuf,
    token: Zeroizing<String>,
    sessions: Box<[Mutex<Option<Session>>; 3]>,
}

struct Session {
    stream: BufStream<SharedClientStream>,
    next: u64,
}

// One outstanding call per lane. A dropped, fully flushed request owns
// its stream until a best-effort Cancel is sent. A partial frame is only
// closed. Disconnect remains the server's independent cleanup path.
struct InFlight(Option<Session>);
impl Drop for InFlight {
    fn drop(&mut self) {
        static DRAIN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);
        let Some(mut session) = self.0.take() else {
            return;
        };
        let Ok(slot) = DRAIN.try_acquire() else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        rt.spawn(async move {
            use tokio::io::AsyncWriteExt;
            let _slot = slot;
            let _ = tokio::time::timeout(Duration::from_millis(150), async {
                ipc::write(
                    &mut session.stream,
                    &Message::Cancel { id: session.next },
                    4096,
                )
                .await?;
                session.stream.flush().await
            })
            .await;
        });
    }
}

fn lane(method: Method) -> usize {
    match method {
        Method::Status | Method::Metrics => 0,
        Method::Compute => 1,
        Method::Delegate | Method::Lease | Method::Release => 2,
    }
}

#[tokio::test]
async fn cancellation_targets_the_inflight_id_and_control_is_independent() {
    let sessions: [Mutex<Option<Session>>; 3] = Default::default();
    let _busy = sessions[lane(Method::Delegate)].lock().await;
    assert!(sessions[lane(Method::Status)].try_lock().is_ok());
    assert!(sessions[lane(Method::Compute)].try_lock().is_ok());
    let mut listener = kvalah_platform::SharedListener::bind().unwrap();
    let path = listener.path.clone();
    let (stream, peer) = tokio::join!(connect_shared(&path), listener.accept());
    let mut peer = tokio::io::BufReader::new(peer.unwrap());
    drop(InFlight(Some(Session {
        stream: BufStream::new(stream.unwrap()),
        next: 42,
    })));
    let frame = tokio::time::timeout(
        Duration::from_secs(2),
        ipc::read::<Message>(&mut peer, 4096),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(frame, Some(Message::Cancel { id: 42 })));
}

impl LocalClient {
    pub(crate) fn load() -> kvalah_offload::Result<Self> {
        let endpoint = env::var_os("KVALAH_OFFLOAD_IPC_ENDPOINT")
            .filter(|path| !path.is_empty() && path.len() <= 4096)
            .map(PathBuf::from)
            .ok_or(Error::InvalidArguments)?;
        let token = Zeroizing::new(
            env::var("KVALAH_OFFLOAD_IPC_TOKEN").map_err(|_| Error::InvalidArguments)?,
        );
        if token.len() != 48 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::InvalidArguments);
        }
        Ok(Self {
            endpoint,
            token,
            sessions: Default::default(),
        })
    }

    async fn open(&self, workspace: &Workspace) -> Result<Session> {
        let start = std::time::Instant::now();
        let stream = connect_shared(&self.endpoint)
            .await
            .map_err(|_| Failure::ModelUnavailable)?;
        let pid = kvalah_platform::peer_pid(&stream).map_err(|_| Error::DeniedPath)?;
        let mut stream = BufStream::new(stream);
        let binding = workspace.delegation_scope();
        tokio::time::timeout(Duration::from_secs(3), async {
            use std::io;
            use tokio::io::AsyncWriteExt;
            let denied = io::ErrorKind::PermissionDenied;
            let nonce = ipc::nonce()?;
            ipc::write(
                &mut stream,
                &First::Challenge {
                    protocol: ipc::PROTOCOL,
                    nonce,
                },
                4096,
            )
            .await?;
            stream.flush().await?;
            let reply = ipc::read::<ipc::ChallengeReply>(&mut stream, 4096)
                .await?
                .ok_or(denied)?;
            let exchange = ipc::Exchange {
                workspace: &binding,
                pid,
                client: reply.client,
                request: nonce,
                reply: reply.nonce,
            };
            exchange.check(&self.token, ipc::Role::Server, &reply.proof)?;
            let response = ipc::Response {
                proof: exchange.sign(&self.token, ipc::Role::Client),
            };
            ipc::write(&mut stream, &response, 4096).await?;
            stream.flush().await?;
            let welcome = ipc::read::<Value>(&mut stream, 4096).await?.ok_or(denied)?;
            if welcome["type"] != "welcome"
                || welcome["protocol"] != ipc::PROTOCOL
                || welcome["scope"] != "workspace"
                || welcome["clientId"] != exchange.client
            {
                return Err(io::Error::from(denied));
            }
            Ok(())
        })
        .await
        .map_err(|_| Failure::ModelUnavailable)?
        .map_err(|_| Error::DeniedPath)?;
        crate::delegated::elapsed("ipc_connect_and_hello", start);
        Ok(Session { stream, next: 0 })
    }

    pub(crate) async fn call(
        &self,
        workspace: &Workspace,
        method: Method,
        args: Value,
        timeout_ms: u64,
    ) -> Result<Value> {
        use tokio::io::AsyncWriteExt;
        let started = std::time::Instant::now();
        let mut shared = self.sessions[lane(method)].lock().await;
        // Moving the channel out makes cancellation close it. A disconnected
        // call is never replayed, even if the server's outcome is ambiguous.
        let mut session = match shared.take() {
            Some(session) => session,
            None => self.open(workspace).await?,
        };
        let timeout_ms = timeout_ms.saturating_sub(started.elapsed().as_millis() as u64);
        if timeout_ms < 100 {
            return Err(Error::Deadline.into());
        }
        session.next += 1;
        let id = session.next;
        ipc::write(
            &mut session.stream,
            &Message::Call {
                id,
                method,
                args,
                timeout_ms,
                background: false,
            },
            ipc::REQUEST_BYTES,
        )
        .await
        .map_err(|_| Failure::ModelInterrupted)?;
        session
            .stream
            .flush()
            .await
            .map_err(|_| Failure::ModelInterrupted)?;
        let mut active = InFlight(Some(session));
        let session = active.0.as_mut().ok_or(Failure::ModelInterrupted)?;
        let reply: Value = ipc::read(&mut session.stream, ipc::RESPONSE_BYTES)
            .await
            .map_err(|_| Failure::ModelInterrupted)?
            .ok_or(Failure::ModelInterrupted)?;
        if reply["type"] != "result" || reply["id"] != id {
            return Err(Failure::ModelInterrupted);
        }
        let result = match reply["ok"].as_bool() {
            Some(true) if reply["result"].is_object() => Ok(reply["result"].clone()),
            Some(false) if reply["error"]["code"].is_string() => Err(wire_failure(
                reply["error"]["code"].as_str().unwrap_or_default(),
            )),
            _ => return Err(Failure::ModelInterrupted),
        };
        *shared = active.0.take();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn impostor_never_receives_bearer_or_workspace() {
        let mut fake = kvalah_platform::SharedListener::bind().unwrap();
        let dir = kvalah_platform::private_tempdir().unwrap();
        let workspace = Workspace::open(dir.path(), &[]).unwrap();
        let client = LocalClient {
            endpoint: fake.path.clone(),
            token: Zeroizing::new("ac".repeat(24)),
            sessions: Default::default(),
        };
        let (result, frame) = tokio::join!(client.open(&workspace), async {
            let mut peer = tokio::io::BufReader::new(fake.accept().await.unwrap());
            ipc::read::<Value>(&mut peer, 4096).await.unwrap().unwrap()
        });
        assert!(result.is_err());
        assert!(!frame.to_string().contains(client.token.as_str()));
        assert!(!frame.to_string().contains(&workspace.delegation_scope()));
        assert_eq!(frame["type"], "challenge");
    }
}
