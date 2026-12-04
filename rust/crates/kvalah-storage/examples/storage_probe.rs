use kvalah_core::{ErrorCode, KvalahError, Sha256Digest, Timestamp};
use kvalah_protocol::{
    hash::sha256,
    tensors::{Layout, Tensor, TensorSpec, verify_file, write_tensors},
};
use kvalah_security::ReplayStore;
use kvalah_storage::*;
use rusqlite::params;
use serde_json::{Value, json};
#[cfg(feature = "fault-injection")]
use std::io::Write;
use std::io::{Seek, SeekFrom};
use std::{
    env, fs,
    io::{self, Cursor as Bytes, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Instant,
};

fn error(code: ErrorCode, why: &str) -> KvalahError {
    KvalahError::new(code, why)
}
fn convert(e: impl std::fmt::Display) -> KvalahError {
    KvalahError::new(ErrorCode::Unavailable, e.to_string())
}
fn now(at: u64) -> Timestamp {
    Timestamp::try_from(at).expect("synthetic clock")
}
fn writer(profile: Profile) -> Result<Storage> {
    let build = env::var("KVALAH_CANDIDATE_SHA").unwrap_or_else(|_| "local-storage-probe".into());
    #[cfg(feature = "fault-injection")]
    if let Ok(phase) = env::var("KVALAH_STORAGE_FAULT") {
        return Storage::open_with_faults(
            profile,
            &build,
            32,
            std::sync::Arc::new(move |event| {
                if phase == format!("{event:?}") {
                    let mut out = io::stdout().lock();
                    writeln!(out, "{}", json!({"reached":phase})).map_err(convert)?;
                    out.flush().map_err(convert)?;
                    drop(out);
                    // The harness kills only the child it just started. It waits
                    // for this marker, ensuring the intended boundary was reached.
                    loop {
                        std::thread::park();
                    }
                }
                Ok(())
            }),
        );
    }
    Storage::open(profile, &build, 32)
}

fn suite(storage: &Storage, all: bool) -> Result<Value> {
    if all {
        for feature in [
            FusionFeature::Training,
            FusionFeature::Evaluation,
            FusionFeature::Composition,
        ] {
            storage.activate_fusion(feature)?.wait()?;
        }
    }
    let values = Store::ALL
        .into_iter()
        .map(|s| storage.inspect(s)?.wait())
        .collect::<Result<Vec<_>>>()?;
    let migrations = storage
        .read(Store::Coordinator, |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT value FROM meta WHERE key LIKE 'kvalah.rust.migration.%' ORDER BY key",
                )
                .map_err(convert)?;
            let items = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(convert)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(convert)?;
            items
                .iter()
                .map(|s| serde_json::from_str::<Value>(s).map_err(convert))
                .collect::<Result<Vec<_>>>()
        })?
        .wait()?;
    Ok(json!({"stores":values,"migrations":migrations}))
}

fn subprocess_node(profile: &Profile, script: &str) -> Result<Value> {
    if !matches!(
        script,
        "seed" | "observe" | "hold" | "use-nonce" | "write-outbox" | "legacy-check"
    ) {
        return Err(error(
            ErrorCode::InvalidSchema,
            "unknown Node fixture operation",
        ));
    }
    let lease = profile.writer(Backend::Node)?;
    lease.verify()?;
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/rust03");
    let encoded = serde_json::to_string(lease.selector()).map_err(convert)?;
    let mut cmd = Command::new("node");
    cmd.current_dir(base)
        .arg("--disable-warning=ExperimentalWarning")
        .arg("--import")
        .arg("./node-fence.mjs")
        .arg("./oracle.mjs")
        .arg(script)
        .arg(profile.path())
        .env("KVALAH_LAB_PROFILE", profile.path())
        .env("KVALAH_LAB_SELECTOR", encoded)
        .stdin(if script == "hold" {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if !cmd.status().map_err(convert)?.success() {
        return Err(error(ErrorCode::Unavailable, "guarded Node writer failed"));
    }
    Ok(json!({"guarded_node":"closed"}))
}

fn exploratory_receipt(path: &Path, id: &str) -> Result<(ExpertCommit, Vec<u8>)> {
    let doc: Value =
        serde_json::from_slice(&fs::read(path.join("candidate.json")).map_err(convert)?)
            .map_err(convert)?;
    let input = fs::read(path.join("candidate.safetensors")).map_err(convert)?;
    let expected = |field: &str| -> Result<String> {
        doc[field]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| error(ErrorCode::InvalidSchema, "missing fixture input"))
    };
    let key = expected("public_key")?;
    let envelope = expected("envelope")?;
    let schema = ["layer.12.A", "layer.12.B"]
        .map(|name| TensorSpec {
            name: name.into(),
            shape: vec![1, 1],
            dtype: "F32".into(),
            trainable: name.ends_with(".B"),
        })
        .to_vec();
    let frozen = expected("frozen")?.parse()?;
    Ok((
        ExpertCommit {
            expert: expected("expert")?.parse()?,
            assignment: id.parse()?,
            device: expected("device")?.parse()?,
            parent: expected("parent")?.parse()?,
            frozen,
            candidate: Artifact {
                sha256: sha256(&input),
                bytes: input.len() as u64,
            },
            predecessor: Cursor { epoch: 0, index: 4 },
            accepted: Cursor { epoch: 0, index: 8 },
            tokens: 425,
            steps: 4,
            at: now(20),
            envelope,
            public_key: key,
            schema,
        },
        input,
    ))
}

fn tensor_sample(path: &Path) -> Result<Value> {
    let a = 0.25f32.to_le_bytes();
    let spec = ["layer.12.A", "layer.12.B"].map(|name| TensorSpec {
        name: name.into(),
        shape: vec![1, 1],
        dtype: "F32".into(),
        trainable: name.ends_with(".B"),
    });
    let mut out = Vec::new();
    for (name, b) in [
        ("parent", 0.0f32),
        ("candidate", 0.5),
        ("wrong-frozen", 0.5),
    ] {
        let a1 = 0.3f32.to_le_bytes();
        let b = b.to_le_bytes();
        let t = [
            Tensor {
                name: &spec[0].name,
                shape: &[1, 1],
                data: if name == "wrong-frozen" { &a1 } else { &a },
            },
            Tensor {
                name: &spec[1].name,
                shape: &[1, 1],
                data: &b,
            },
        ];
        let mut bytes = Vec::new();
        write_tensors(&mut bytes, &t, Layout::Fusion, None, 1024)?;
        let verified = verify_file(
            &mut Bytes::new(&bytes),
            bytes.len() as u64,
            Layout::Fusion,
            Some(&spec),
        )?;
        fs::write(path.join(format!("{name}.safetensors")), bytes).map_err(convert)?;
        out.push(json!({"name":name,"digest":verified.sha256,"frozen":verified.frozen}));
    }
    Ok(json!(out))
}

fn main() {
    match run() {
        Ok(value) => println!("{value}"),
        Err(e) => {
            println!("{}", json!({"error":e.code.name(),"message":e.message}));
            std::process::exit(1);
        }
    }
}

fn run() -> Result<Value> {
    let args: Vec<String> = env::args().skip(1).collect();
    let arg = |i: usize| {
        args.get(i)
            .map(String::as_str)
            .ok_or_else(|| error(ErrorCode::InvalidSchema, "missing storage probe argument"))
    };
    let mode = arg(0)?;
    let path = PathBuf::from(arg(1)?);
    match mode {
        "new" => {
            let mode = if args.get(2).is_some_and(|s| s == "node") {
                Backend::Node
            } else {
                Backend::Rust
            };
            return Ok(json!(Profile::create(&path, mode)?.selector()?));
        }
        "sample" => return tensor_sample(&path),
        "verify" => return Ok(json!(verify_snapshot(&path)?)),
        "restore" => {
            return Ok(json!(
                restore_snapshot(&path, Path::new(arg(2)?), Backend::Rust)?.selector()?
            ));
        }
        "cas-publish" => {
            let file = fs::File::open(arg(2)?).map_err(convert)?;
            let artifact = Artifact {
                sha256: arg(3)?.parse()?,
                bytes: file.metadata().map_err(convert)?.len(),
            };
            return Ok(json!({"published":Cas::open(&path)?.publish(artifact,file)?}));
        }
        "stream" | "stream-profile" => {
            let source = Path::new(arg(2)?);
            let layout: StreamLayout =
                serde_json::from_slice(&fs::read(arg(3)?).map_err(convert)?).map_err(convert)?;
            let stop = args
                .get(4)
                .map(|n| n.parse::<usize>())
                .transpose()
                .map_err(convert)?;
            let store = StreamStore::open(&path, layout.bytes.saturating_mul(2))?;
            let mut reader = fs::File::open(source).map_err(convert)?;
            let start = Instant::now();
            let usage = kvalah_platform::process_usage().map_err(convert)?;
            let mut timings = StreamTimings::default();
            let received = store.receive_profiled(
                &layout,
                |index, part| {
                    if Some(index) == stop {
                        return Err(error(ErrorCode::Stopped, "intentional transfer suspension"));
                    }
                    let mut data = vec![0; part.bytes as usize];
                    reader
                        .seek(SeekFrom::Start(index as u64 * layout.chunk_bytes))
                        .map_err(convert)?;
                    reader.read_exact(&mut data).map_err(convert)?;
                    Ok(data)
                },
                (mode == "stream-profile").then_some(&mut timings),
            )?;
            let upload_ms = start.elapsed().as_secs_f64() * 1e3;
            let begin = Instant::now();
            let mut published = store.contents(&layout)?;
            let bytes = io::copy(&mut published, &mut io::sink()).map_err(convert)?;
            let download_ms = begin.elapsed().as_secs_f64() * 1e3;
            let begin = Instant::now();
            let sha = kvalah_protocol::hash::sha256_file(source).map_err(convert)?;
            let hash_ms = begin.elapsed().as_secs_f64() * 1e3;
            let after = kvalah_platform::process_usage().map_err(convert)?;
            return Ok(
                json!({"receipt":received,"upload_ms":upload_ms,"download_ms":download_ms,"sha256_ms":hash_ms,"sha256":sha,
                "phases":(mode == "stream-profile").then_some(timings),
                "bytes":bytes,"cpu_us":after.cpu_us-usage.cpu_us,"peak_rss_bytes":after.peak_rss_bytes}),
            );
        }
        _ => (),
    }
    let profile = Profile::open(&path)?;
    match mode {
        "node" => return subprocess_node(&profile, arg(2)?),
        "selector" => return Ok(json!(profile.selector()?)),
        "select-rust" => {
            let lease = profile.writer(Backend::Node)?;
            let expected = lease.closed_node_watermark()?;
            return Ok(json!(lease.handoff_closed_node(expected)?));
        }
        _ => (),
    }
    let s = writer(profile)?;
    match mode {
        "bench-db" => bench_db(&s, &path, 1000),
        "inspect" => suite(&s, args.get(2).is_some_and(|s| s == "all")),
        "nonce" => {
            let device = arg(2)?.parse()?;
            let num = arg(4)?.parse().map_err(convert)?;
            PersistentReplay::new(s, ReplayContext::Enrollment).claim(
                arg(3)?,
                &device,
                now(num),
            )?;
            Ok(json!({"claimed":true}))
        }
        "snapshot" => Ok(json!(s.backup(PathBuf::from(arg(2)?))?.wait()?)),
        "watermark" => Ok(json!(s.watermark()?.wait()?)),
        "select-node" => {
            let started = Instant::now();
            let expected: Sha256Digest = arg(2)?.parse()?;
            let next = s.handoff_to_node(expected)?.wait()?;
            Ok(json!({"selector":next,"elapsed_ms":started.elapsed().as_secs_f64()*1000.0}))
        }
        "accept" | "commit" => {
            let (update, input) = exploratory_receipt(&path, arg(2)?)?;
            let complete = if mode == "commit" {
                s.commit_expert(update, Bytes::new(input))?
            } else {
                s.accept_expert(update, Bytes::new(input))?
            };
            let ack = complete.wait()?;
            let sha = ack.receipt_digest();
            let status = if let Some(key) = args.get(3) {
                FileOutbox::open(&path.join("worker/outbox"))?.acknowledge(
                    key.parse()?,
                    &ack,
                    now(20),
                )?
            } else {
                ack.status()
            };
            Ok(json!({"state":status,"receipt_sha256":sha}))
        }
        "outbox" => {
            let meta = fs::read(path.join("outbox-input.json")).map_err(convert)?;
            let blob = fs::File::open(path.join("candidate.safetensors")).map_err(convert)?;
            let root = path.join("worker/outbox");
            fs::create_dir_all(&root).map_err(convert)?;
            let outbox = FileOutbox::open(&root)?;
            let e = outbox.put(&meta, blob)?;
            let mut payload = Vec::new();
            outbox
                .bytes(e.key)?
                .read_to_end(&mut payload)
                .map_err(convert)?;
            Ok(json!({"key":e.key,"state":e.state,"payload_sha256":sha256(&payload)}))
        }
        "step" => {
            let index = arg(2)?.parse::<u64>().map_err(convert)?;
            s.transaction(Store::StepOutbox, move |tx| {
                StepOutbox::add(
                    tx,
                    &"assignment-storage".parse()?,
                    &json!({
                        "step":index,"loss":1.75,"supervised_tokens":425
                    }),
                )
            })?
            .wait()?;
            Ok(json!({"step":index}))
        }
        "quota" => {
            let bytes = arg(2)?.parse().map_err(convert)?;
            let epoch = arg(3)?.parse().map_err(convert)?;
            let id = sha256(arg(4)?.as_bytes());
            Ok(json!(
                s.transaction(Store::StoragePeer, move |tx| account_traffic(
                    tx,
                    id,
                    bytes,
                    now(epoch),
                    1024
                ))?
                .wait()?
            ))
        }
        "insert-update" => {
            let data = fs::read(path.join("chunk-fixture.safetensors")).map_err(convert)?;
            let hash = sha256(&data).to_string();
            s.transaction(Store::Coordinator,move|tx| {
                tx.execute("INSERT INTO updates(update_id,idempotency_key,task_id,device_id,payload_sha,bytes,state,meta,created_at) VALUES ('update-storage','storage-idempotency','task-storage','dev-alpha',?,?,'declared','{}',0)",
                    params![hash,data.len()]).map_err(convert)?;
                Ok(())
            })?.wait()?;
            Ok(json!({"declared":true}))
        }
        "chunk-begin" | "chunk-put" | "chunk-complete" => {
            let chunks = Chunks::new(s);
            let id = "update-storage".to_owned();
            let device = "dev-alpha".parse()?;
            let session = "ses-alpha".parse()?;
            let at = now(20);
            if mode == "chunk-begin" {
                return Ok(json!(
                    chunks.begin(id, device, session, at, 256 << 10)?.wait()?
                ));
            }
            if mode == "chunk-complete" {
                return Ok(json!(chunks.complete(id, device, session, at)?.wait()??));
            }
            let idx = arg(2)?.parse::<usize>().map_err(convert)?;
            let content = fs::read(path.join("chunk-fixture.safetensors")).map_err(convert)?;
            let data = content
                .chunks(256 << 10)
                .nth(idx)
                .ok_or_else(|| error(ErrorCode::InvalidSchema, "chunk index"))?
                .to_vec();
            let hash = if let Some(hash) = args.get(3) {
                hash.parse()?
            } else {
                sha256(&data)
            };
            Ok(json!(
                chunks
                    .put(ChunkPart {
                        id,
                        device,
                        session,
                        now: at,
                        index: idx as u64,
                        hash,
                        data
                    })?
                    .wait()?
            ))
        }
        _ => Err(error(
            ErrorCode::InvalidSchema,
            "unknown storage probe operation",
        )),
    }
}

fn bench_db(s: &Storage, path: &Path, n: usize) -> Result<Value> {
    s.transaction(Store::Coordinator,|tx| {
        for i in 0..1024 {
            tx.execute("INSERT INTO devices(id,public_key,alias,state,created_at) VALUES(?,?,?,'active',0)",
                params![format!("id-{i}"),format!("key-{i}"),"device"]).map_err(convert)?;
        }
        Ok(())
    })?.wait()?;
    for i in 0..20 {
        s.read(Store::Coordinator, move |c| {
            c.query_row(
                "SELECT id FROM devices WHERE id=?",
                [format!("id-{i}")],
                |r| r.get::<_, String>(0),
            )
            .map_err(convert)
        })?
        .wait()?;
    }
    let mut timings = std::collections::BTreeMap::new();
    let before = kvalah_platform::process_usage().map_err(convert)?;
    for op in [
        "point_read",
        "indexed_search",
        "batch_insert",
        "transaction_commit",
        "heartbeat",
        "mixed",
    ] {
        let mut observed = Vec::with_capacity(n);
        for i in 0..n {
            let start = Instant::now();
            match op{
                "point_read"=>{
                    s.read(Store::Coordinator,move|conn|conn.query_row("SELECT id FROM devices WHERE id=?",[format!("id-{i}")],|r|r.get::<_,String>(0)).map_err(convert))?.wait()?;
                }
                "indexed_search"=>{
                    s.read(Store::Coordinator,move|conn|conn.query_row("SELECT id FROM devices WHERE public_key=?",[format!("key-{i}")],|r|r.get::<_,String>(0)).map_err(convert))?.wait()?;
                }
                _=>s.transaction(Store::Coordinator,move|tx|{
                    if matches!(op,"heartbeat"|"mixed"){
                        tx.execute("UPDATE devices SET last_heartbeat=? WHERE id=?",params![i,format!("id-{i}")]).map_err(convert)?;
                    }else if op=="batch_insert" {
                        for entry in 0..4 {
                            tx.execute("INSERT INTO events(ts,severity,code) VALUES(?,'info','fixture')",[i*4+entry]).map_err(convert)?;
                        }
                    }else{
                        tx.execute("INSERT OR REPLACE INTO meta VALUES('benchmark',?)",[i.to_string()]).map_err(convert)?;
                    }
                    if op=="mixed" {
                        tx.query_row("SELECT last_heartbeat FROM devices WHERE public_key=?",[format!("key-{i}")],|r|r.get::<_,u64>(0)).map_err(convert)?;
                    }
                    Ok(())
                })?.wait()?,
            }
            observed.push(start.elapsed().as_secs_f64() * 1e3);
        }
        timings.insert(op, observed);
    }
    let wal = fs::metadata(path.join("coordinator/db/coordinator.sqlite-wal"))
        .map(|m| m.len())
        .unwrap_or(0);
    let start = Instant::now();
    let checkpoint = s.checkpoint(Store::Coordinator)?.wait()?;
    let wal_checkpoint_ms = start.elapsed().as_secs_f64() * 1e3;
    let start = Instant::now();
    s.backup(path.with_extension("sqlite-bench-backup"))?
        .wait()?;
    let backup_ms = start.elapsed().as_secs_f64() * 1e3;
    let after = kvalah_platform::process_usage().map_err(convert)?;
    Ok(
        json!({"samples_ms":timings,"wal_bytes":wal,"checkpoint":checkpoint,"wal_checkpoint_ms":wal_checkpoint_ms,"backup_ms":backup_ms,
        "cpu_us":after.cpu_us-before.cpu_us,"peak_rss_bytes":after.peak_rss_bytes,"sqlite":s.inspect(Store::Coordinator)?.wait()?.diagnostics}),
    )
}
