//! Bounded JSONL messages for the native local Offload IPC service.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::io;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL: u16 = 1;
pub const REQUEST_BYTES: usize = 256 * 1024;
pub const RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const CONNECTION_LIMIT: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Workspace,
    Device,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    Compute,
    Delegate,
    Status,
    Metrics,
    Lease,
    Release,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", deny_unknown_fields, rename_all = "lowercase")]
pub enum First {
    Challenge {
        protocol: u16,
        nonce: [u8; 32],
    },
    Hello {
        protocol: u16,
        token: String,
        scope: Scope,
        workspace: Option<String>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", deny_unknown_fields, rename_all = "lowercase")]
pub enum Message {
    Call {
        id: u64,
        method: Method,
        args: Value,
        #[serde(rename = "timeoutMs")]
        timeout_ms: u64,
        #[serde(default)]
        background: bool,
    },
    Cancel {
        id: u64,
    },
}

/// Workspace-only challenge. The workspace is implicit in both proofs and
/// never accepted from the connecting process. Each side contributes entropy.
pub fn nonce() -> io::Result<[u8; 32]> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut nonce = [0; 32];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| io::Error::other("IPC entropy unavailable"))?;
    Ok(nonce)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChallengeReply {
    pub nonce: [u8; 32],
    pub client: u64,
    pub proof: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub proof: [u8; 32],
}

pub enum Role {
    Server,
    Client,
}

pub struct Exchange<'a> {
    pub workspace: &'a str,
    pub pid: u32,
    pub client: u64,
    pub request: [u8; 32],
    pub reply: [u8; 32],
}

impl Exchange<'_> {
    fn authentication(&self, token: &str, role: Role) -> (ring::hmac::Key, Vec<u8>) {
        use ring::hmac::{HMAC_SHA256, Key};
        let role = match role {
            Role::Server => b"server",
            Role::Client => b"client",
        };
        let transcript = [
            b"kvalah/offload/ipc/workspace/1/".as_slice(),
            role,
            &PROTOCOL.to_be_bytes(),
            &self.pid.to_be_bytes(),
            &self.client.to_be_bytes(),
            &self.request,
            &self.reply,
            self.workspace.as_bytes(),
        ]
        .concat();
        (Key::new(HMAC_SHA256, token.as_bytes()), transcript)
    }
    pub fn sign(&self, token: &str, role: Role) -> [u8; 32] {
        let (key, message) = self.authentication(token, role);
        let mut proof = [0; 32];
        proof.copy_from_slice(ring::hmac::sign(&key, &message).as_ref());
        proof
    }
    pub fn check(&self, token: &str, role: Role, proof: &[u8; 32]) -> io::Result<()> {
        let (key, message) = self.authentication(token, role);
        ring::hmac::verify(&key, &message, proof)
            .map_err(|_| io::ErrorKind::PermissionDenied.into())
    }
}

#[test]
fn proofs_cannot_cross_roles_processes_workspaces_or_sessions() {
    let mut x = Exchange {
        workspace: "test-a",
        pid: 7,
        client: 1,
        request: [2; 32],
        reply: [3; 32],
    };
    let proof = x.sign("key", Role::Server);
    assert!(x.check("key", Role::Server, &proof).is_ok());
    assert!(x.check("key", Role::Client, &proof).is_err());
    assert!(x.check("rotated", Role::Server, &proof).is_err());
    x.pid += 1;
    assert!(x.check("key", Role::Server, &proof).is_err());
    x.pid -= 1;
    x.workspace = "test-b";
    assert!(x.check("key", Role::Server, &proof).is_err());
    x.workspace = "test-a";
    x.reply[0] += 1;
    assert!(x.check("key", Role::Server, &proof).is_err());
    x.reply[0] -= 1;
    x.request[4] += 1;
    assert!(x.check("key", Role::Server, &proof).is_err());
}

pub async fn read<T: DeserializeOwned>(
    reader: &mut (impl AsyncBufRead + Unpin),
    limit: usize,
) -> io::Result<Option<T>> {
    let mut frame = Vec::new();
    let size = reader
        .take(limit as u64 + 1)
        .read_until(b'\n', &mut frame)
        .await?;
    if size == 0 {
        return Ok(None);
    }
    if size > limit || frame.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid IPC frame length",
        ));
    }
    serde_json::from_slice(&frame)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid IPC frame"))
}

pub async fn write(
    writer: &mut (impl AsyncWrite + Unpin),
    frame: &impl Serialize,
    limit: usize,
) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(frame)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid IPC message"))?;
    if bytes.len() >= limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC message exceeds capacity",
        ));
    }
    bytes.push(b'\n');
    writer.write_all(&bytes).await
}
