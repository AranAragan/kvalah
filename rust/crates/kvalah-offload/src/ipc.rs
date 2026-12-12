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
