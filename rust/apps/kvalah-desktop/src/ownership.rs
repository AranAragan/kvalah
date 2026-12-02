//! Host-wide execution exclusion underneath the existing workload admission.
//! EOF before quiescence preserves an unconfirmed owner across process crashes.
use kvalah_scheduler::Workload;
use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::TryLockError;
use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Fence {
    generation: u64,
    owner: Option<Workload>,
}

fn send(value: Value) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &value)?;
    out.write_all(b"\n")?;
    out.flush()
}
fn command(input: &mut impl BufRead) -> io::Result<Value> {
    let mut line = String::new();
    input.take(256).read_line(&mut line)?;
    if !line.ends_with('\n') {
        return Err(io::Error::other("missing ownership acknowledgement"));
    }
    serde_json::from_str(&line).map_err(io::Error::other)
}
pub fn serve(path: &Path, workload: Workload) -> io::Result<()> {
    let dir = Directory::open(path).map_err(io::Error::other)?;
    let lock = dir.lock_file(".resource-lock").map_err(io::Error::other)?;
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if start.elapsed() < Duration::from_secs(30) => {
                std::thread::sleep(Duration::from_millis(25))
            }
            Err(TryLockError::WouldBlock) => {
                send(json!({"error":"RESOURCE_BUSY"}))?;
                return Ok(());
            }
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
    let name = "resource-ownership.json";
    let mut fence: Fence = match dir.read(name, 4096).map_err(io::Error::other)? {
        None => Fence::default(),
        Some(bytes) => serde_json::from_slice(&bytes)?,
    };
    if fence.owner.is_some() {
        send(json!({"error":"RESOURCE_QUIESCENCE_UNCONFIRMED","generation":fence.generation}))?;
        return Ok(());
    }
    fence.generation = fence
        .generation
        .checked_add(1)
        .ok_or_else(|| io::Error::other("ownership generation exhausted"))?;
    let generation = fence.generation;
    let mut input = io::stdin().lock();
    send(json!({"state":"offered","generation":generation}))?;
    if command(&mut input)? != json!({"op":"accept","generation":generation}) {
        return Err(io::Error::other("invalid ownership acceptance"));
    }
    fence.owner = Some(workload);
    dir.replace(name, &serde_json::to_vec(&fence)?)
        .map_err(io::Error::other)?;
    send(json!({"state":"owned","generation":generation}))?;
    if command(&mut input)? != json!({"op":"quiesced","generation":generation}) {
        return Err(io::Error::other("unconfirmed resource owner"));
    }
    fence.owner = None;
    dir.replace(name, &serde_json::to_vec(&fence)?)
        .map_err(io::Error::other)?;
    send(json!({"state":"released","generation":generation}))
}
