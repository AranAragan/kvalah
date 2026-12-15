mod delegated;
mod ipc_client;
mod payload;
mod wire;

use kvalah_offload::{DEFAULT_TIMEOUT_MS, Error, Workspace};
use payload::Mode;
use std::env;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

const MAX_PAYLOAD_CHARS: usize = 1_000_000;
const DEFAULT_PAYLOAD_CHARS: usize = 60_000;

struct Settings {
    workspace: Workspace,
    payload: Mode,
    max_chars: usize,
    timeout: Duration,
    delegated: Option<delegated::Bridge>,
}

impl Settings {
    fn load() -> Result<Self, Error> {
        let args: Vec<_> = env::args_os().skip(1).collect();
        let root = match args.as_slice() {
            [] => env::var_os("KVALAH_WORKSPACE").map(PathBuf::from),
            [flag, root] if flag == "--workspace" => Some(PathBuf::from(root)),
            _ => return Err(Error::InvalidArguments),
        }
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or(Error::InvalidWorkspace)?;

        let deny = match env::var("KVALAH_SECRET_DENY") {
            Err(env::VarError::NotPresent) => Vec::new(),
            Err(env::VarError::NotUnicode(_)) => return Err(Error::InvalidSecretPolicy),
            Ok(patterns) if patterns.len() > 16 * 512 => return Err(Error::InvalidSecretPolicy),
            Ok(patterns) => serde_json::from_str::<Vec<String>>(&patterns).unwrap_or_else(|_| {
                patterns
                    .split(";;")
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_owned)
                    .collect()
            }),
        };
        let payload = match env::var("KVALAH_MCP_PAYLOAD").as_deref() {
            Ok("text") => Mode::Text,
            Ok("structured") => Mode::Structured,
            _ => Mode::Both,
        };
        let max_chars = integer("KVALAH_MCP_MAX_CHARS")
            .filter(|&n| n != 0)
            .unwrap_or(DEFAULT_PAYLOAD_CHARS)
            .clamp(2_000, MAX_PAYLOAD_CHARS);
        let timeout_ms = integer("KVALAH_DET_TIMEOUT_MS")
            .filter(|&n| n != 0)
            .unwrap_or(DEFAULT_TIMEOUT_MS as usize)
            .clamp(100, DEFAULT_TIMEOUT_MS as usize);
        Ok(Self {
            workspace: if env::var("KVALAH_NATIVE_ANALYSIS_CACHE").as_deref() == Ok("1") {
                Workspace::open_with_analysis_cache(&root, &deny)?
            } else {
                Workspace::open(&root, &deny)?
            },
            payload,
            max_chars,
            timeout: Duration::from_millis(timeout_ms as u64),
            delegated: delegated::Bridge::load()?,
        })
    }
}

fn integer(name: &str) -> Option<usize> {
    env::var(name).ok()?.parse().ok()
}

fn main() -> ExitCode {
    let settings = match Settings::load() {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("kvalah-offload-mcp: {} {}", error.code(), error.message());
            return ExitCode::FAILURE;
        }
    };

    match wire::serve(settings) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(_) => {
            eprintln!("kvalah-offload-mcp: STDIO_FAILURE");
            ExitCode::FAILURE
        }
    }
}
