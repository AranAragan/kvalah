//! Private read-only desktop protocol. The launcher owns the anonymous pipe pair.
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

pub const MAX_FRAME: usize = 64 * 1024;
pub const VERSION: u8 = 1;
pub const BUILD: &str = env!("KVALAH_DAEMON_COMMIT");

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    version: u8,
    id: u64,
    command: Command,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Hello { scope: String },
    Ping {},
    Health {},
    Build {},
    State {},
    Diagnostics {},
    Probe {},
    TestTokenize {},
    Cancel { target: u64 },
    Shutdown {},
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid local IPC frame")
}

/// One big-endian u32 length and exactly that many strict UTF-8 JSON bytes.
pub fn read_request<R: Read>(reader: &mut R) -> io::Result<Option<Request>> {
    let mut length = [0; 4];
    if reader.read(&mut length[..1])? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut length[1..])?;
    let n = u32::from_be_bytes(length) as usize;
    if !(1..=MAX_FRAME).contains(&n) {
        return Err(invalid());
    }
    let mut body = vec![0; n];
    reader.read_exact(&mut body)?;
    let req: Request = serde_json::from_slice(&body).map_err(|_| invalid())?;
    if req.id == 0 || req.id > 9_007_199_254_740_991 {
        return Err(invalid());
    }
    Ok(Some(req))
}

fn reply(writer: &Mutex<impl Write>, id: u64, value: Result<Value, String>) -> io::Result<()> {
    let frame = match value {
        Ok(result) => json!({"version":VERSION,"id":id,"ok":true,"result":result}),
        Err(code) => json!({"version":VERSION,"id":id,"ok":false,"code":code}),
    };
    let bytes = serde_json::to_vec(&frame)?;
    if bytes.len() > MAX_FRAME {
        return Err(invalid());
    }
    let mut writer = writer.lock().map_err(|_| invalid())?;
    writer.write_all(&(bytes.len() as u32).to_be_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()
}

#[derive(Clone, Copy)]
pub enum Operation {
    Probe,
    TestTokenize,
}

struct Job {
    id: u64,
    op: Operation,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    active: Option<(u64, Arc<AtomicBool>)>,
    last_probe: Option<Value>,
    last_probe_error: Option<String>,
}

impl State {
    fn view(&self) -> Value {
        json!({"daemon_alive":true,"ipc_ready":true,
            "python_ready":self.last_probe.is_some() && self.last_probe_error.is_none(),
            "compute_admission":"not_evaluated","busy":self.active.is_some(),
            "last_probe":self.last_probe,"last_probe_error":self.last_probe_error})
    }
    fn abort(&self) {
        if let Some((_, cancel)) = &self.active {
            cancel.store(true, Ordering::Release);
        }
    }
}

pub fn serve<R, W, F>(mut reader: R, writer: W, mut run: F) -> io::Result<()>
where
    R: Read,
    W: Write + Send,
    F: FnMut(Operation, &AtomicBool) -> Result<Value, String> + Send,
{
    let writer = Mutex::new(writer);
    let state = Mutex::new(State::default());
    thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel::<Job>(1);
        let worker = scope.spawn(|| -> io::Result<()> {
            for job in rx {
                let mut result = run(job.op, &job.cancel);
                let mut current = state.lock().map_err(|_| invalid())?;
                if job.cancel.load(Ordering::Acquire) {
                    result = Err("CANCELLED".into());
                }
                if matches!(job.op, Operation::Probe) {
                    match &result {
                        Ok(value) => {
                            current.last_probe = Some(value.clone());
                            current.last_probe_error = None;
                        }
                        Err(code) => current.last_probe_error = Some(code.clone()),
                    }
                }
                current.active = None;
                drop(current);
                reply(&writer, job.id, result)?;
            }
            Ok(())
        });
        let session = (|| {
            let mut authenticated = false;
            let mut last_id = 0;
            while let Some(req) = read_request(&mut reader)? {
                let id = req.id;
                if req.version != VERSION || id <= last_id {
                    reply(&writer, id, Err("IPC_PROTOCOL".into()))?;
                    return Err(invalid());
                }
                last_id = id;
                if !authenticated {
                    if !matches!(req.command, Command::Hello { ref scope } if scope == "desktop.read")
                    {
                        reply(&writer, id, Err("IPC_SCOPE".into()))?;
                        return Err(invalid());
                    }
                    authenticated = true;
                    reply(
                        &writer,
                        id,
                        Ok(json!({"scope":"desktop.read","protocol":VERSION})),
                    )?;
                    continue;
                }
                let result = match req.command {
                    Command::Hello { .. } => Err("IPC_PROTOCOL".into()),
                    Command::Ping {} => Ok(json!({"pong":true})),
                    Command::Build {} => Ok(
                        json!({"commit":BUILD,"version":env!("CARGO_PKG_VERSION"),"os":std::env::consts::OS,"arch":std::env::consts::ARCH}),
                    ),
                    Command::Health {} | Command::State {} | Command::Diagnostics {} => {
                        Ok(state.lock().map_err(|_| invalid())?.view())
                    }
                    Command::Cancel { target } => {
                        let current = state.lock().map_err(|_| invalid())?;
                        let active = current.active.as_ref().is_some_and(|(id, _)| *id == target);
                        if active {
                            current.abort();
                        }
                        Ok(json!({"cancelled":active}))
                    }
                    Command::Shutdown {} => {
                        state.lock().map_err(|_| invalid())?.abort();
                        reply(&writer, id, Ok(json!({"closing":true})))?;
                        break;
                    }
                    Command::Probe {} | Command::TestTokenize {} => {
                        let mut current = state.lock().map_err(|_| invalid())?;
                        if current.active.is_some() {
                            Err("QUEUE_FULL".into())
                        } else {
                            let cancel = Arc::new(AtomicBool::new(false));
                            let op = if matches!(req.command, Command::Probe {}) {
                                Operation::Probe
                            } else {
                                Operation::TestTokenize
                            };
                            current.active = Some((id, cancel.clone()));
                            tx.try_send(Job { id, op, cancel }).map_err(|_| invalid())?;
                            continue;
                        }
                    }
                };
                reply(&writer, id, result)?;
            }
            Ok(())
        })();
        state.lock().map_err(|_| invalid())?.abort();
        drop(tx);
        let completed = worker.join().map_err(|_| invalid())?;
        session.and(completed)
    })
}
