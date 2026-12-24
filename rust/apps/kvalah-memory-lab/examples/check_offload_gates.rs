use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    fmt::Write,
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

const RECEIPT_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Identity {
    status: String,
    source: String,
    desktop_sha256: String,
    mcp_sha256: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Load {
    parallel: usize,
    rounds: usize,
    latency_ms: Vec<f64>,
    errors: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Verification {
    verification_v2: bool,
    node_differential: Differential,
    cancellation: Cancellation,
}

#[derive(Deserialize)]
struct Differential {
    direct: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Cancellation {
    provider_disconnected: bool,
    unknown_owner_fenced: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Http {
    proof_regression: Proof,
}

#[derive(Deserialize)]
struct Proof {
    gate: Threshold,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Threshold {
    threshold_passed: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ipc {
    ipc_authentication_and_scope: bool,
    ipc_rejected_malformed_incomplete_and_replay: bool,
    ipc_device_lease_ownership: bool,
    ipc_double_release_denied: bool,
    ipc_safe_draft_cache: bool,
    ipc_restart_retains_fence_and_rotates_authority: bool,
    ipc_overlong_frame_rejected: bool,
    ipc_cross_user: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Principal {
    status: String,
    code: String,
    distinct_principal: bool,
}

#[derive(Clone, Copy)]
enum Runner {
    Windows,
    Unix,
}

fn require(ok: bool, reason: &str) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, reason))
    }
}

fn hex(value: &str, width: usize) -> bool {
    value.len() == width
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn hex_digest(digest: &[u8]) -> String {
    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(&mut encoded, "{byte:02x}").expect("writing to a String cannot fail");
    }
    encoded
}

fn read(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    require(
        fs::symlink_metadata(path)?.is_file(),
        "expected a regular receipt file",
    )?;
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    require(bytes.len() as u64 <= limit, "Offload receipt exceeds limit")?;
    Ok(bytes)
}

fn binary_sha256(path: &Path) -> io::Result<String> {
    require(
        fs::metadata(path)?.is_file(),
        "Offload binary is not a file",
    )?;
    let mut file = File::open(path)?;
    let mut chunk = [0; 16 * 1024];
    let mut digest = Sha256::new();
    loop {
        let count = file.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        digest.update(&chunk[..count]);
    }
    Ok(hex_digest(&digest.finalize()))
}

fn read_record<T: serde::de::DeserializeOwned>(
    directory: &Path,
    name: &'static str,
) -> io::Result<(T, String)> {
    let raw = read(&directory.join(format!("{name}.json")), RECEIPT_LIMIT)?;
    let record = serde_json::from_slice(&raw)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("{name}: {error}")))?;
    Ok((record, hex_digest(&Sha256::digest(&raw))))
}

#[derive(Deserialize)]
struct LoadReceipt {
    #[serde(flatten)]
    identity: Identity,
    #[serde(flatten)]
    load: Load,
}

#[derive(Deserialize)]
struct ContractReceipt<T> {
    #[serde(flatten)]
    identity: Identity,
    checks: Checks<T>,
}

#[derive(Deserialize)]
struct Checks<T> {
    #[serde(flatten)]
    verification: Verification,
    #[serde(flatten)]
    scenario: T,
}

fn validate(
    directory: &Path,
    revision: &str,
    runner: Runner,
    binaries: Option<(&Path, &Path)>,
) -> io::Result<Value> {
    require(hex(revision, 40), "invalid expected Offload checkout SHA")?;
    let checkout = read(&directory.join("source-sha.txt"), 128)?;
    require(
        std::str::from_utf8(&checkout)
            .map_err(io::Error::other)?
            .trim()
            == revision,
        "Offload checkout SHA differs",
    )?;
    let (http, http_sha): (ContractReceipt<Http>, _) = read_record(directory, "delegation-sdk")?;
    let (ipc, ipc_sha): (ContractReceipt<Ipc>, _) = read_record(directory, "shared-sdk")?;
    let (load, load_sha): (LoadReceipt, _) = read_record(directory, "shared-load")?;

    let identity = &load.identity;
    require(
        hex(&identity.desktop_sha256, 64) && hex(&identity.mcp_sha256, 64),
        "invalid Desktop or MCP binary SHA-256",
    )?;
    for (name, receipt) in [
        ("delegation-sdk", &http.identity),
        ("shared-sdk", &ipc.identity),
        ("shared-load", identity),
    ] {
        require(
            receipt.status == "PASS" && receipt.source == revision,
            &format!("{name}: status or source differs"),
        )?;
        require(
            receipt.mcp_sha256 == identity.mcp_sha256
                && receipt.desktop_sha256 == identity.desktop_sha256,
            &format!("{name}: binary identity differs"),
        )?;
    }
    if let Some((desktop, mcp)) = binaries {
        require(
            binary_sha256(desktop)? == identity.desktop_sha256
                && binary_sha256(mcp)? == identity.mcp_sha256,
            "Offload receipts differ from the tested executable bytes",
        )?;
    }

    let latency = &load.load.latency_ms;
    require(
        load.load.parallel == 10
            && load.load.rounds == 8
            && latency.len() == 80
            && latency
                .iter()
                .all(|duration| duration.is_finite() && *duration >= 0.0)
            && load.load.errors.is_empty(),
        "mixed Offload load receipt differs",
    )?;
    for (name, verification) in [
        ("delegation-sdk", &http.checks.verification),
        ("shared-sdk", &ipc.checks.verification),
    ] {
        require(
            verification.verification_v2 && verification.node_differential.direct,
            &format!("{name}: verification or direct comparison missing"),
        )?;
        require(
            verification.cancellation.provider_disconnected
                && verification.cancellation.unknown_owner_fenced,
            &format!("{name}: cancellation or fencing proof missing"),
        )?;
    }
    require(
        http.checks.scenario.proof_regression.gate.threshold_passed,
        "Offload quality threshold failed",
    )?;
    let ipc = ipc.checks.scenario;
    for (satisfied, label) in [
        (ipc.ipc_authentication_and_scope, "authentication and scope"),
        (
            ipc.ipc_rejected_malformed_incomplete_and_replay,
            "malformed, incomplete or replay rejection",
        ),
        (ipc.ipc_device_lease_ownership, "device lease ownership"),
        (ipc.ipc_double_release_denied, "double release denial"),
        (ipc.ipc_safe_draft_cache, "safe draft cache"),
        (
            ipc.ipc_restart_retains_fence_and_rotates_authority,
            "restart and authority rotation",
        ),
        (ipc.ipc_overlong_frame_rejected, "overlong frame rejection"),
    ] {
        require(satisfied, &format!("Offload IPC {label} proof missing"))?;
    }
    require(ipc.ipc_cross_user.is_object(), "cross-user receipt missing")?;
    if matches!(runner, Runner::Unix) {
        let principal: Principal = serde_json::from_value(ipc.ipc_cross_user.clone())?;
        require(
            principal.status == "PASS"
                && principal.code == "EACCES"
                && principal.distinct_principal,
            "distinct Offload principal denial missing",
        )?;
    }
    Ok(json!({
        "schema": 1,
        "status": "PASS",
        "source": revision,
        "requests": latency.len(),
        "receipts": BTreeMap::from([
            ("delegation-sdk", http_sha),
            ("shared-sdk", ipc_sha),
            ("shared-load", load_sha),
        ]),
        "osPrincipal": ipc.ipc_cross_user,
        "scope": "mandatory software contracts only",
    }))
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [directory, revision, runner, binaries @ ..] = args.as_slice() else {
        return Err(io::Error::other(
            "expected evidence directory, checkout SHA, runner OS and optional Desktop and MCP binaries",
        ));
    };
    let binaries = match binaries {
        [] => None,
        [desktop, mcp] => Some((Path::new(desktop), Path::new(mcp))),
        _ => return Err(io::Error::other("expected both Offload binaries")),
    };
    let runner = match runner.to_str() {
        Some("Windows") => Runner::Windows,
        Some("Linux" | "macOS") => Runner::Unix,
        _ => return Err(io::Error::other("unknown Offload runner OS")),
    };
    let revision = revision
        .to_str()
        .ok_or_else(|| io::Error::other("invalid Offload checkout SHA"))?;
    let report = validate(Path::new(directory), revision, runner, binaries)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}
