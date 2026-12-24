use kvalah_protocol::hash::sha256;
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

const GGUF: &str = "270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d";
const MEMBERS: &[&str] = &[
    "provenance.txt",
    "configure.log",
    "engines.log",
    "desktop.log",
    "upstream-rpc.log",
    "native-rpc.log",
    "completion-native-rpc.json",
];

#[derive(Deserialize)]
struct Completion {
    status: String,
    model_sha256: String,
    controlled_cpu: bool,
    worker_backend: String,
    physical: String,
    ownership: Ownership,
    installation: serde_json::Value,
    native_pool: Pool,
}

#[derive(Deserialize)]
struct Ownership {
    desktop: [u32; 3],
    backend: String,
    node_in_desktop_backend: bool,
}

#[derive(Deserialize)]
struct Pool {
    layers: Vec<String>,
    text_bytes: u64,
    requested_context: u32,
    actual_context: u32,
    traffic: [Traffic; 2],
    error_after_worker_loss: String,
    settings_restored: bool,
    all_native_leases_quiesced: bool,
}

#[derive(Deserialize)]
struct Traffic {
    rpc: usize,
    bytes_up: u64,
    bytes_down: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberPin {
    name: String,
    sha256: String,
}

fn require(valid: bool, reason: &'static str) -> io::Result<()> {
    if valid {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, reason))
    }
}

fn hex(s: &str, width: usize) -> bool {
    s.len() == width
        && s.bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn read(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    require(
        fs::symlink_metadata(path)?.is_file(),
        "invalid CPU RPC witness",
    )?;
    let mut raw = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut raw)?;
    require(
        raw.len() as u64 <= limit,
        "CPU RPC witness exceeds its bound",
    )?;
    Ok(raw)
}

fn provenance<'a>(
    input: &'a str,
    commit: &str,
    tree: &str,
    lock: &str,
    run: &str,
) -> io::Result<BTreeMap<&'a str, &'a str>> {
    let mut fields = BTreeMap::new();
    let mut files = BTreeMap::new();
    for line in input.lines() {
        if let Some((digest, path)) = line.split_once("  ") {
            let name = path.rsplit('/').next().unwrap_or(path);
            require(
                hex(digest, 64) && files.insert(name, digest).is_none(),
                "invalid or duplicate CPU RPC file identity",
            )?;
        } else if let Some((field, value)) = line.split_once('=') {
            require(
                fields.insert(field, value).is_none(),
                "duplicate CPU RPC provenance field",
            )?;
        } else {
            return Err(io::Error::other("unknown CPU RPC provenance row"));
        }
    }
    require(
        fields
            == BTreeMap::from([
                ("commit", commit),
                ("tree", tree),
                ("runner_os", "macOS"),
                ("runner_arch", "ARM64"),
                ("run_id", run),
            ]),
        "CPU RPC commit, tree or Hosted runner differs",
    )?;
    require(
        files.keys().copied().collect::<Vec<_>>()
            == [
                "Cargo.lock",
                "ggml-rpc-server",
                "kvalah-desktop",
                "llama-server",
            ]
            && files.get("Cargo.lock") == Some(&lock)
            && files.values().copied().collect::<BTreeSet<_>>().len() == 4,
        "CPU RPC lockfile or binary identities differ",
    )?;
    Ok(files)
}

fn completion(result: &Completion) -> io::Result<()> {
    let owner = &result.ownership;
    let pool = &result.native_pool;
    require(
        result.status == "PASS"
            && result.model_sha256 == GGUF
            && result.controlled_cpu
            && result.worker_backend == "CPU"
            && result.physical == "NOT RUN"
            && result.installation.is_null(),
        "CPU RPC is not the frozen no-install CPU fixture",
    )?;
    require(
        owner.backend == "Rust"
            && !owner.node_in_desktop_backend
            && owner.desktop.iter().all(|pid| *pid > 0)
            && owner.desktop.into_iter().collect::<BTreeSet<_>>().len() == 3,
        "CPU RPC needs three distinct native Desktop processes",
    )?;
    require(
        ["RPC0", "RPC1"].iter().all(|device| {
            pool.layers
                .iter()
                .any(|line| line.contains(&format!("assigned to device {device}")))
        }) && pool.text_bytes > 0
            && pool.requested_context == 4096
            && (1025..=4096).contains(&pool.actual_context),
        "CPU RPC placement, context or completion is incomplete",
    )?;
    require(
        pool.traffic.iter().enumerate().all(|(index, traffic)| {
            traffic.rpc == index && traffic.bytes_up > 0 && traffic.bytes_down > 0
        }),
        "CPU RPC requires bidirectional traffic for both workers",
    )?;
    require(
        !pool.error_after_worker_loss.is_empty()
            && pool.settings_restored
            && pool.all_native_leases_quiesced,
        "CPU RPC failure or release receipt is incomplete",
    )
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [directory, manifest, identity @ ..] = args.as_slice() else {
        return Err(io::Error::other(
            "expected CPU RPC primary directory, external member digest list and candidate identities",
        ));
    };
    let identity = identity
        .iter()
        .filter_map(|value| value.to_str())
        .collect::<Vec<_>>();
    let [commit, tree, lock, run] = identity.as_slice() else {
        return Err(io::Error::other(
            "expected checkout SHA, tree, Cargo.lock SHA and official run ID",
        ));
    };
    require(
        args.len() == 6
            && hex(commit, 40)
            && hex(tree, 40)
            && hex(lock, 64)
            && run.parse::<u64>().is_ok_and(|run| run > 0),
        "invalid externally expected CPU RPC identity",
    )?;
    let files = MEMBERS
        .iter()
        .map(|&name| Ok((name, read(&Path::new(directory).join(name), 8_000_000)?)))
        .collect::<io::Result<BTreeMap<_, _>>>()?;
    let digests: BTreeMap<_, _> = files
        .iter()
        .map(|(&name, raw)| (name, sha256(raw).to_string()))
        .collect();
    let expected: Vec<MemberPin> = serde_json::from_slice(&read(Path::new(manifest), 8_192)?)?;
    require(
        expected.len() == MEMBERS.len()
            && expected
                .iter()
                .map(|pin| (pin.name.as_str(), pin.sha256.as_str()))
                .collect::<BTreeMap<_, _>>()
                == digests
                    .iter()
                    .map(|(&name, digest)| (name, digest.as_str()))
                    .collect(),
        "CPU RPC primary hashes differ from the external member digests",
    )?;
    let text = |name| std::str::from_utf8(&files[name]).map_err(io::Error::other);
    let images = provenance(text("provenance.txt")?, commit, tree, lock, run)?;
    let configure = text("configure.log")?;
    require(
        configure.contains("-- Including CPU backend")
            && configure.contains("-- Including RPC backend")
            && ["Metal", "CUDA", "Vulkan", "HIP", "SYCL"]
                .iter()
                .all(|backend| !configure.contains(&format!("-- Including {backend} backend"))),
        "CPU and RPC backend configuration is incomplete or includes GPU",
    )?;
    let engines = text("engines.log")?;
    require(
        engines.contains("Built target llama-server")
            && engines.contains("Built target ggml-rpc-server")
            && text("desktop.log")?.contains("Finished `release` profile"),
        "CPU RPC engines or Rust Desktop release build is missing",
    )?;
    require(
        text("native-rpc.log")?.contains("PASS three Rust Desktop processes, paired CPU pool"),
        "CPU RPC did not reach its managed native terminal",
    )?;
    let result: Completion = serde_json::from_slice(&files["completion-native-rpc.json"])?;
    completion(&result)?;
    serde_json::to_writer_pretty(
        io::stdout().lock(),
        &json!({
            "contract": "kvalah-hosted-macos-cpu-rpc/1",
            "commit": commit,
            "tree": tree,
            "run_id": run,
            "declared_image_sha256": images,
            "primary_sha256": digests,
            "processes": result.ownership.desktop.len(),
            "rpc_peers": result.native_pool.traffic.len(),
            "scope": "Hosted loopback software fixture",
            "physical_campaign_credit": 0,
        }),
    )?;
    println!();
    Ok(())
}
