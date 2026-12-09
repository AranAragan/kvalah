use crate::Failure;
use serde::Deserialize;
use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;

/// RPC endpoints reaching this layer are local forwards owned by the paired
/// peers. Never pass a renderer-supplied LAN address to llama.cpp's raw RPC.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PoolPlan {
    model: PathBuf,
    port: u16,
    ctx: u32,
    local_gpu: bool,
    rpc: Vec<SocketAddr>,
    devices: Option<Vec<String>>,
    alias: String,
    api_key: String,
    #[serde(skip)]
    cpu_only: bool,
}

impl PoolPlan {
    pub fn local_cpu(model: PathBuf, port: u16, ctx: u32, api_key: String) -> Self {
        Self {
            model,
            port,
            ctx,
            local_gpu: false,
            rpc: Vec::new(),
            devices: None,
            alias: "kvalah-gguf".into(),
            api_key,
            cpu_only: true,
        }
    }

    pub fn args(self) -> Result<Vec<String>, Failure> {
        let invalid = Failure::InvalidModelRequest;
        if !self.model.is_absolute()
            || self.port == 0
            || !(512..=1_048_576).contains(&self.ctx)
            || self.rpc.len() > 64
            || (!self.cpu_only && !self.local_gpu && self.rpc.is_empty())
            || self
                .rpc
                .iter()
                .any(|ep| !ep.ip().is_loopback() || ep.port() == 0)
            || self.rpc.iter().collect::<HashSet<_>>().len() != self.rpc.len()
            || self.alias.is_empty()
            || self.alias.len() > 128
            || self.api_key.len() > 512
        {
            return Err(invalid);
        }
        crate::gguf::inspect_file(&self.model).map_err(|_| invalid)?;
        let mut args = vec![
            "-m".into(),
            self.model.to_str().ok_or(invalid)?.into(),
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            self.port.to_string(),
            "-c".into(),
            self.ctx.to_string(),
            "-ngl".into(),
            if self.cpu_only { "0" } else { "999" }.into(),
            "-np".into(),
            "1".into(),
            "--alias".into(),
            self.alias,
            "--jinja".into(),
        ];
        if !self.rpc.is_empty() {
            args.extend([
                "--rpc".into(),
                self.rpc
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            ]);
        }
        let devices = self.devices.unwrap_or_default();
        if !devices.is_empty() {
            if devices.len() > 128
                || devices.iter().any(|s| {
                    !s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                        || !s
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                })
            {
                return Err(invalid);
            }
            args.extend(["--device".into(), devices.join(",")]);
        } else if self.cpu_only {
            args.extend(["--device".into(), "none".into()]);
        } else if !self.local_gpu {
            args.extend([
                "--device".into(),
                (0..self.rpc.len())
                    .map(|i| format!("RPC{i}"))
                    .collect::<Vec<_>>()
                    .join(","),
            ]);
        }
        if !self.api_key.is_empty() {
            args.extend(["--api-key".into(), self.api_key]);
        }
        Ok(args)
    }
}
