//! Reproduce the registered file reducer fixtures with the native Fusion pipeline.
use kvalah_fusion::aggregation::{self, FusionRound, Source, Update};
use kvalah_protocol::{
    hash::sha256_reader,
    tensors::{self, Layout, MAX_STREAM_BYTES, TensorSpec},
};
use kvalah_storage::StreamLayout;
use serde_json::json;
use std::{
    error::Error,
    fs::{File, OpenOptions},
    io::{self, Seek, Write},
    path::Path,
    time::Instant,
};

struct Fixture {
    width: u64,
    inner: u64,
    artifact_bytes: u64,
    chunks: usize,
    expected: &'static str,
    frozen: &'static str,
}

// Digests from the original small and full fixtures. The smoke command
// checks the native output against them without running the old reducer.
const SMALL: Fixture = Fixture {
    width: 64,
    inner: 128,
    artifact_bytes: 98_584,
    chunks: 1,
    expected: "6f96077483bc80f531d9249504c2bf94fd1588b5b9e0ca694a7dfda04d576225",
    frozen: "9a193a0a59af1baa03ad6b6c57ff7b83e96b8aa6dd16d215cf3605f384c43ebd",
};
const FULL: Fixture = Fixture {
    width: 3_072,
    inner: 9_216,
    artifact_bytes: 339_738_936,
    chunks: 82,
    expected: "580f6ecb68e302c83fceae180c4da259003a47a8e977e64067f64bb5b9b676b2",
    frozen: "a87031f68c71e0cc38c080def1e8256df444a3d4018511c2e6709a3977b3d568",
};

fn tensor(name: &str, shape: [u64; 2], trainable: bool) -> TensorSpec {
    TensorSpec {
        name: format!("layers.0.fusion.{name}.weight"),
        shape: shape.to_vec(),
        dtype: "F32".into(),
        trainable,
    }
}

fn new_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

fn write_fixture(
    path: &Path,
    schema: &[TensorSpec],
    values: impl Fn(&TensorSpec) -> f32,
) -> Result<(), Box<dyn Error>> {
    let mut file = new_file(path)?;
    tensors::write_tensor_header(&mut file, schema, Layout::Fusion, None, MAX_STREAM_BYTES)?;
    let mut ordered: Vec<_> = schema.iter().collect();
    ordered.sort_unstable_by_key(|spec| spec.name.as_str());
    let mut block = [0; 64 * 1024];
    for spec in ordered {
        let bytes = values(spec).to_le_bytes();
        for sample in block.chunks_exact_mut(bytes.len()) {
            sample.copy_from_slice(&bytes);
        }
        let size = spec.shape.iter().product::<u64>() * bytes.len() as u64;
        for offset in (0..size).step_by(block.len()) {
            let used = (size - offset).min(block.len() as u64) as usize;
            file.write_all(&block[..used])?;
        }
    }
    file.sync_all()?;
    Ok(())
}

fn source(path: &Path) -> io::Result<Source<File>> {
    let mut reader = File::open(path)?;
    let bytes = reader.metadata()?.len();
    let sha256 = sha256_reader(&mut reader)?;
    reader.rewind()?;
    Ok(Source {
        reader,
        bytes,
        sha256,
    })
}

#[cfg(target_os = "linux")]
fn rss() -> Result<u64, Box<dyn Error>> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let rss = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .ok_or(io::Error::other("process RSS is unavailable"))?;
    let mut columns = rss.split_ascii_whitespace();
    match (columns.next(), columns.next(), columns.next()) {
        (Some(value), Some("kB"), None) => Ok(value
            .parse::<u64>()?
            .checked_mul(1024)
            .ok_or(io::Error::other("process RSS overflow"))?),
        _ => Err(io::Error::other("unexpected process RSS units").into()),
    }
}

#[cfg(target_os = "macos")]
fn rss() -> Result<u64, Box<dyn Error>> {
    let measured = std::process::Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .env_clear()
        .output()?;
    if !measured.status.success() {
        return Err(io::Error::other("process RSS sample failed").into());
    }
    Ok(std::str::from_utf8(&measured.stdout)?
        .trim()
        .parse::<u64>()?
        .checked_mul(1024)
        .ok_or(io::Error::other("process RSS overflow"))?)
}

#[cfg(windows)]
fn rss() -> Result<u64, Box<dyn Error>> {
    Ok(kvalah_platform::current_process_working_set()?)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn rss() -> Result<u64, Box<dyn Error>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "process RSS sampling is unavailable",
    )
    .into())
}

fn smoke(output: &Path, fixture: &Fixture) -> Result<(), Box<dyn Error>> {
    let start = Instant::now();
    let scratch = kvalah_platform::private_tempdir()?;
    let base = scratch.path().join("base.safetensors");
    let result = scratch.path().join("result.safetensors");
    let (width, inner) = (fixture.width, fixture.inner);
    let targets = [tensor("down", [width, inner], true)];
    let schema = [
        tensor("gate", [inner, width], false),
        tensor("up", [inner, width], false),
        targets[0].clone(),
    ];
    write_fixture(
        &base,
        &schema,
        |spec| if spec.trainable { 0.0 } else { 0.00025 },
    )?;
    let mut updates = Vec::new();
    for (name, tokens, delta) in [("b", 3, 0.003), ("a", 1, 0.001)] {
        let file = scratch.path().join(format!("{name}.safetensors"));
        write_fixture(&file, &targets, |_| delta)?;
        updates.push(Update {
            id: name.into(),
            device: name.into(),
            tokens,
            file: source(&file)?,
            mask: None,
        });
    }
    let mut parent = source(&base)?;
    let prior = tensors::verify_file(
        &mut parent.reader,
        parent.bytes,
        Layout::Fusion,
        Some(&schema),
    )?;
    let setup_ms = (start.elapsed().as_secs_f64() * 1000.0).round();
    let settings = FusionRound {
        schema: &schema,
        frozen: prior.frozen,
        min_devices: 2,
        max_delta_norm: 1024.0,
        required_coverage: None,
    };
    let memory_before = rss()?;
    let reducing = Instant::now();
    let reduced = aggregation::file_backed(parent, updates, new_file(&result)?, &settings)?;
    let reducer_ms = (reducing.elapsed().as_secs_f64() * 1000.0).round();
    let memory_after = rss()?;
    let layout = StreamLayout::index(&mut File::open(result)?, MAX_STREAM_BYTES)?;
    if reduced.total != 4
        || reduced.order != ["a", "b"]
        || reduced.weights != [1, 3]
        || reduced.frozen != prior.frozen
        || reduced.frozen.to_string() != fixture.frozen
        || layout.sha256.to_string() != fixture.expected
        || layout.bytes != fixture.artifact_bytes
        || reduced.bytes != layout.bytes
        || layout.parts.len() != fixture.chunks
    {
        return Err(
            io::Error::other("native shard reduction differs from the original fixture").into(),
        );
    }
    let report = json!({"classification":"MEASURED","shape":[width,inner],
        "tensor_payload_bytes":width*inner*3*4,"artifact_bytes":layout.bytes,
        "chunks":layout.parts.len(),"exact_expected_sha256":layout.sha256,"frozen_sha256":reduced.frozen,
        "reducer_ms":reducer_ms,"setup_ms":setup_ms,"rss_before_bytes":memory_before,"rss_after_bytes":memory_after,
        "memory_scope":"process samples immediately before and after the bounded file reducer"});
    let mut file = new_file(output)?;
    serde_json::to_writer_pretty(&mut file, &report)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    println!("KVALAH_FUSION_SHARD {report}");
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let output = args
        .next()
        .ok_or(io::Error::other("expected <results.json> [small|full]"))?;
    let mode = args.next();
    let fixture = match mode.as_deref().and_then(|name| name.to_str()) {
        Some("full") => &FULL,
        Some("small") => &SMALL,
        None if mode.is_none() => &SMALL,
        _ => return Err(io::Error::other("expected shard size small or full").into()),
    };
    if args.next().is_some() {
        return Err(io::Error::other("unexpected shard smoke argument").into());
    }
    smoke(Path::new(&output), fixture)
}
