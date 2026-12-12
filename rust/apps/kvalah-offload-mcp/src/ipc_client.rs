use crate::delegated::wire_failure;
use kvalah_offload::{
    Error, Workspace,
    delegation::{Failure, Result},
    ipc::{self, First, Message, Method, Scope},
};
use kvalah_platform::{SharedClientStream, connect_shared};
use serde_json::Value;
use std::{env, path::PathBuf, time::Duration};
use tokio::{io::BufStream, sync::Mutex};
use zeroize::Zeroizing;

pub(crate) struct LocalClient {
    endpoint: PathBuf,
    token: Zeroizing<String>,
    session: Mutex<Option<Session>>,
}

struct Session {
    stream: BufStream<SharedClientStream>,
    next: u64,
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
            session: Mutex::new(None),
        })
    }

    async fn open(&self, workspace: &Workspace) -> Result<Session> {
        let start = std::time::Instant::now();
        let stream = connect_shared(&self.endpoint)
            .await
            .map_err(|_| Failure::ModelUnavailable)?;
        let mut stream = BufStream::new(stream);
        let hello = First::Hello {
            protocol: ipc::PROTOCOL,
            token: self.token.to_string(),
            scope: Scope::Workspace,
            workspace: Some(workspace.delegation_scope()),
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            use tokio::io::AsyncWriteExt;
            ipc::write(&mut stream, &hello, 4096).await?;
            stream.flush().await?;
            ipc::read::<Value>(&mut stream, 4096).await
        })
        .await
        .map_err(|_| Failure::ModelUnavailable)?
        .map_err(|_| Error::DeniedPath)?
        .filter(|reply| {
            reply["type"] == "welcome"
                && reply["protocol"] == ipc::PROTOCOL
                && reply["scope"] == "workspace"
                && reply["clientId"].is_u64()
        })
        .ok_or(Error::DeniedPath)?;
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
        let mut shared = self.session.lock().await;
        // Moving the channel out makes cancellation close it. A disconnected
        // call is never replayed, even if the server's outcome is ambiguous.
        let mut session = match shared.take() {
            Some(session) => session,
            None => self.open(workspace).await?,
        };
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
        *shared = Some(session);
        result
    }
}
