use kvalah_memory_lab::offload_routing::review;
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File},
    io::{self, Read},
    path::Path,
    process::ExitCode,
};

fn executable_sha(path: &Path) -> io::Result<String> {
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::other("expected the tested MCP executable"));
    }
    let mut digest = Sha256::new();
    let mut file = File::open(path)?;
    let mut buffer = [0; 64 * 1024];
    loop {
        let amount = file.read(&mut buffer)?;
        if amount == 0 {
            break;
        }
        digest.update(&buffer[..amount]);
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn main() -> io::Result<ExitCode> {
    const LIMIT: u64 = 1 << 20;
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [path, commit, source, binary] = args.as_slice() else {
        return Err(io::Error::other(
            "expected ROUTING_JSON COMMIT (--binary EXE | --historical-digest SHA256)",
        ));
    };
    let commit = commit
        .to_str()
        .ok_or_else(|| io::Error::other("invalid commit"))?;
    let (sha, require_capture) = if source == "--binary" {
        (executable_sha(Path::new(binary))?, true)
    } else if source == "--historical-digest" {
        (binary.to_string_lossy().into_owned(), false)
    } else {
        return Err(io::Error::other(
            "expected a real executable or historical binary digest",
        ));
    };
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other(
            "expected a regular Offload routing fixture receipt",
        ));
    }
    let mut raw = Vec::new();
    File::open(path)?.take(LIMIT + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > LIMIT {
        return Err(io::Error::other(
            "Offload routing fixture receipt exceeds its bound",
        ));
    }
    let report = review(&raw, commit, &sha, require_capture)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(if report.passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
