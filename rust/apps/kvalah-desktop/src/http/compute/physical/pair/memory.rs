//! One consumed grant per offline MT01 phase. Execution and recovery stay in
//! the Desktop supervisor. No free-form interpreter code is supplied by a job.
use super::{short, *};
use crate::http::compute::physical::{MemoryReserve, coexist};
use crate::ownership::lab;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
};

const PROTOCOL: &str = "728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51";
const RUNTIME: &str = "acb7b904f1f6040afd9afecaf6e04960c9a8f215671c1b80af1ff822b9677ae5";
const PYTHON: &str = "0b471133e110cfb53a061cad528ce8e517d7b9ac41a0a396c39ad795a487fc14";
const DONOR: &str = "58858233513d76b8703e72eed6ce16807b523328188e13329257fb9594462945";
const RECIPIENT: &str = "fdf756fa7fcbe7404d5c60e26bff1a0c8b8aa1f72ced49e7dd0210fe288fb7fe";
const FROZEN_ROWS: &str = "bbeefd6e3b5ea8522633db74af125df21a22221143e085db98a2de324beef1f1";
const BANK: &str = "9f91b1da22d6cd07696a3bc454ef4743221af37b0e89fee609a0bceb58aa7681";
const SHORT: &str = "score-short";
const SHORT_FOUR: &str = "score-short-four";
const SHORT_CACHE: &str = "score-short-cache-v1";
const UI: &str = kvalah_memory_lab::ui_qualification::MODE;
const PEERS: [&str; 3] = ["rog", "mac", "s21"];
const LAUNCHER_DENIAL: &str = "isolated_distributed_launcher_unavailable";
const LAUNCH: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../scripts/lab/memory-transfer/launch.py"
));
const KERNEL: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../scripts/lab/memory-transfer/kernel.py"
));

#[derive(Debug)]
struct BeforeOwnerStop;

impl std::fmt::Display for BeforeOwnerStop {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("before-owner Stop revoked the protected grant")
    }
}

impl std::error::Error for BeforeOwnerStop {}

enum Scorer {
    Native(short::cuda::Worker),
    Legacy(OwnedProcess),
}

impl Scorer {
    fn drive(&mut self, monitor: &mut Monitor, role: &str, rows: Option<u32>) -> io::Result<()> {
        match self {
            Self::Native(worker) => worker.drive(monitor, rows),
            Self::Legacy(child) => monitor.drive(child, role, false, false, rows),
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        match self {
            Self::Native(worker) => worker.try_wait(),
            Self::Legacy(child) => child.try_wait(),
        }
    }

    fn drain(&mut self, timeout: Duration) -> io::Result<()> {
        match self {
            Self::Native(worker) => worker.drain(timeout),
            Self::Legacy(child) => child.drain_after_exit(timeout).map(|_| ()),
        }
    }

    fn terminate(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        match self {
            Self::Native(worker) => worker.terminate(),
            Self::Legacy(child) => child.terminate(),
        }
    }

    fn pid(&self) -> Option<u32> {
        match self {
            Self::Native(worker) => Some(worker.pid()),
            Self::Legacy(child) => child.id(),
        }
    }

    fn scoring_parent(&self) -> Option<u32> {
        match self {
            Self::Native(_) => Some(std::process::id()),
            Self::Legacy(child) => child.id(),
        }
    }
}

fn check(value: bool) -> io::Result<()> {
    value.then_some(()).ok_or_else(invalid)
}
fn pin(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}
#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Packet {
    pub mode: String,
    pub n: usize,
    pub files: BTreeMap<String, String>,
    pub protocol: String,
    pub root: PathBuf,
}
impl Packet {
    fn validate(&self) -> io::Result<()> {
        let (rows, model) = match (self.mode.as_str(), self.n) {
            ("extract", 256) => (
                "20b2221a4e2775f8c83e0944423f44f9bd22e0262b6995fcf38dfee2ac58d5f3",
                DONOR,
            ),
            ("fit", 256) => (
                "22697ee9a91e712d9e6cd509138c1c0906ba76fe3454fb2d0c0ff26e8f9cc399",
                RECIPIENT,
            ),
            ("score-donor", 64) => (
                "6f8b235fc603cae0488fbdcbd89b559beed2941b6ec4b565c932cd42b09227b4",
                DONOR,
            ),
            ("score-target", 64) => (
                "e681a8ae377d07388f72f7e91201ca47c84fea70d6dd8173808f10cbf9b5642f",
                RECIPIENT,
            ),
            ("score-donor", 128) => (
                "4a3faf5cc73cd4f9c466dcbcb7b8e66e21f35b218f2d8a4c21fa4506e011c52c",
                DONOR,
            ),
            (
                "score-target" | "score-local" | "score-three" | "score-four" | "score-phone"
                | "score-drop",
                128,
            ) => (FROZEN_ROWS, RECIPIENT),
            (SHORT, 1) | (SHORT_FOUR | SHORT_CACHE, 3) | (UI, _) => (
                kvalah_memory_lab::short_pages::Selection::parse(&self.mode, self.n)?.input(),
                RECIPIENT,
            ),
            _ => return Err(invalid()),
        };
        let mut required = vec!["rows.json", "model.safetensors"];
        if self.mode.starts_with("score-")
            && !matches!(self.mode.as_str(), "score-target" | "score-donor")
        {
            required.extend(["bank.json", "memory.safetensors"]);
            check(
                self.files.get("bank.json").is_some_and(|x| x == BANK)
                    && self.files.get("memory.safetensors").is_some_and(|x| {
                        x == "37b02b12bbc0e5ea1d800ba11b4401410157fa962019114c8dfc7458ffec0c2b"
                    }),
            )?;
        } else if model == RECIPIENT {
            required.extend(["table.safetensors", "keys.json"]);
            if self.mode != "fit" {
                required.extend(["matched.safetensors", "memory.safetensors"]);
            }
        }
        check(
            self.protocol == PROTOCOL
                && self.root.is_absolute()
                && self.files.len() == required.len()
                && required
                    .iter()
                    .all(|&k| self.files.get(k).is_some_and(|x| pin(x)))
                && self.files["rows.json"] == rows
                && self.files["model.safetensors"] == model,
        )
    }

    fn needs_isolated_launcher(&self) -> bool {
        matches!(self.mode.as_str(), SHORT | SHORT_FOUR | SHORT_CACHE | UI)
            || (self.mode.starts_with("score-") && self.n >= 128)
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Spec {
    python: PathBuf,
    pub uuid: String,
    pub runtime: PathBuf,
    pub package: String,
    sid: String,
    excluded: Vec<PathBuf>,
    pub packet: Packet,
    #[serde(default)]
    pub route_sha256: Option<String>,
    #[serde(default)]
    pub short_source: Option<PathBuf>,
    #[serde(default)]
    pub short_prior: Option<short::Prior>,
}

fn short_row(frozen: &[u8], short: &[u8], short_pin: &str) -> io::Result<Value> {
    check(lab::digest(frozen) == FROZEN_ROWS && lab::digest(short) == short_pin)?;
    let all: Vec<Value> = serde_json::from_slice(frozen)?;
    let [one]: [Value; 1] = serde_json::from_slice(short)?;
    check(
        all.len() == 128
            && one == all[0]
            && one.get("label").is_none()
            && one["hash"].as_str().is_some_and(pin),
    )?;
    Ok(one)
}

type ShortReads = BTreeMap<String, BTreeSet<String>>;

fn short_reads(row: &Value, raw: &[u8]) -> io::Result<ShortReads> {
    check(lab::digest(raw) == BANK)?;
    let bank: Value = serde_json::from_slice(raw)?;
    let ids = bank["ids"]
        .as_object()
        .filter(|ids| ids.len() == 1200)
        .ok_or_else(invalid)?;
    let groups: Vec<Vec<String>> = serde_json::from_value(row["query"].clone())?;
    check(groups.len() <= 192)?;
    let protocol = kvalah_transport::parse_certificate_pin(PROTOCOL).map_err(|_| invalid())?;
    let mut reads = ShortReads::new();
    for key in groups
        .iter()
        .filter_map(|group| group.iter().find(|key| ids.contains_key(*key)))
    {
        let key_bytes = kvalah_transport::parse_certificate_pin(key).map_err(|_| invalid())?;
        let role = ["msi", "rog", "mac", "s21"]
            .into_iter()
            .max_by_key(|role| {
                lab::digest(
                    &[
                        b"MT01/placement/v1".as_slice(),
                        &protocol,
                        &key_bytes,
                        role.as_bytes(),
                    ]
                    .concat(),
                )
            })
            .ok_or_else(invalid)?;
        if role != "msi" {
            let id = ids[key].as_str().filter(|id| pin(id)).ok_or_else(invalid)?;
            reads.entry(role.into()).or_default().insert(id.into());
        }
    }
    check(!reads.is_empty())?;
    Ok(reads)
}

fn read_rows(file: &Path, max: u64) -> io::Result<Vec<u8>> {
    let file = fs::File::open(file)?;
    let mut raw = Vec::new();
    file.take(max + 1).read_to_end(&mut raw)?;
    check(raw.len() as u64 <= max)?;
    Ok(raw)
}

fn require_isolated_launcher(packet: &Packet) -> io::Result<()> {
    if packet.needs_isolated_launcher() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            LAUNCHER_DENIAL,
        ));
    }
    Ok(())
}

pub(super) fn command(path: &Path, mode: &OsStr, args: &[OsString]) -> io::Result<()> {
    let root = lab::traffic_root(path)?;
    let d = Directory::open(path).map_err(io::Error::other)?;
    let raw = required(&d, "memory.json")?;
    let plan: Spec = serde_json::from_slice(&raw)?;
    let pinning = lab::digest(&raw);
    let scope = format!("mt01-{}", plan.packet.mode);
    if mode == "--memory-stop" {
        let expected = match args {
            [] => None,
            [value] => {
                let exact = value.to_str().ok_or_else(invalid)?;
                let generation = exact.parse::<u64>().map_err(io::Error::other)?;
                check(generation > 0 && generation.to_string() == exact)?;
                Some(generation)
            }
            _ => return Err(invalid()),
        };
        println!(
            "{}",
            request_stop(path, &d, &pinning, &scope, expected, false)?
        );
        return Ok(());
    }
    if mode == "--memory-traffic-finish" {
        return finish_traffic(path, &d, &plan, &pinning, &scope, args);
    }
    base_enabled(path)?;
    plan.packet.validate()?;
    let short_command = matches!(
        mode.to_str(),
        Some(
            "--memory-short-consent"
                | "--memory-short-run"
                | "--memory-short-owned"
                | "--memory-short-probe"
                | "--memory-short-deliver"
                | "--memory-short-preflight"
                | "--memory-short-observe"
                | "--memory-short-result"
                | "--memory-short-phone-status"
                | "--memory-short-phone-qualify"
                | "--memory-short-ui-stop-observe"
        )
    );
    let short_mode = matches!(plan.packet.mode.as_str(), SHORT | SHORT_FOUR | SHORT_CACHE);
    let cache_phone_start = mode == "--memory-short-phone-qualify";
    let cache_phone_status = mode == "--memory-short-phone-status";
    check(!(cache_phone_start || cache_phone_status) || plan.packet.mode == SHORT_CACHE)?;
    let ui_mode = plan.packet.mode == UI;
    let ui_command = matches!(
        mode.to_str(),
        Some(
            "--memory-ui-qualification-consent"
                | "--memory-ui-qualification-run"
                | "--memory-ui-qualification-owned"
                | "--memory-ui-qualification-result"
                | "--memory-ui-qualification-preflight"
                | "--memory-ui-qualification-phone-status"
                | "--memory-ui-qualification-phone-prepare"
                | "--memory-ui-qualification-phone-refresh"
                | "--memory-ui-qualification-observation-request"
                | "--memory-ui-qualification-observe"
                | "--memory-ui-qualification-observe-window"
                | "--memory-ui-qualification-review-readiness"
        )
    );
    if ui_command != ui_mode {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "UI qualification requires its dedicated protected commands",
        ));
    }
    let campaign_mode = plan.packet.mode == "score-four" && plan.short_source.is_some();
    let campaign_command = matches!(
        mode.to_str(),
        Some(
            "--memory-campaign-consent"
                | "--memory-campaign-run"
                | "--memory-campaign-owned"
                | "--memory-campaign-preflight"
                | "--memory-campaign-observe"
                | "--memory-campaign-result"
                | "--memory-campaign-readiness"
                | "--memory-campaign-observation-request"
                | "--memory-campaign-assemble-readiness"
                | "--memory-campaign-phone-prepare"
                | "--memory-campaign-phone-status"
                | "--memory-campaign-phone-start"
                | "--memory-campaign-phone-refresh"
        )
    );
    let protected = short_command || campaign_command || ui_command;
    let capture_request = short::capture::ShortCapture::parse(mode, args)?;
    let captured_short = capture_request.is_some();
    let before_owner_probe = matches!(
        &capture_request,
        Some(short::capture::ShortCapture::StopBeforeOwner)
    );
    check(!before_owner_probe || plan.packet.mode == SHORT)?;
    let pinned_capture = if let Some(short::capture::ShortCapture::Pinned(pins)) = capture_request {
        check(path.is_absolute())?;
        pins.verify(
            &fragment::digest_file(&std::env::current_exe()?)?,
            &pinning,
            plan.route_sha256.as_deref(),
        )?;
        true
    } else {
        false
    };
    check((short_mode || campaign_mode || ui_mode) == plan.short_source.is_some())?;
    check(
        matches!(plan.packet.mode.as_str(), SHORT_FOUR | SHORT_CACHE) == plan.short_prior.is_some(),
    )?;
    check((!short_command || short_mode) && (!campaign_command || campaign_mode))?;
    check(plan.excluded.len() == if protected || campaign_mode { 4 } else { 3 })?;
    check(
        plan.package
            .strip_prefix("Kvalah.MT01.")
            .is_some_and(|v| v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()))
            && plan.runtime.is_absolute()
            && plan.python.is_absolute()
            && pin(&plan.sid)
            && plan.excluded.iter().all(|p| {
                p.is_absolute()
                    && !p.starts_with(&plan.runtime)
                    && !p.starts_with(&plan.packet.root)
            })
            && plan.uuid.strip_prefix("GPU-").is_some_and(|s| {
                s.len() == 36 && s.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit())
            }),
    )?;
    if let Some(route) = &plan.route_sha256 {
        let configured = if campaign_mode || ui_mode {
            let selection =
                kvalah_memory_lab::short_pages::Selection::parse(&plan.packet.mode, plan.packet.n)?;
            short::route_bytes(&d, selection)?
        } else {
            required(&d, "route.json")?
        };
        check(
            pin(route)
                && matches!(
                    plan.packet.mode.as_str(),
                    "score-local"
                        | "score-three"
                        | "score-four"
                        | "score-phone"
                        | "score-drop"
                        | SHORT
                        | SHORT_FOUR
                        | SHORT_CACHE
                        | UI
                )
                && lab::digest(&configured) == *route,
        )?;
    }
    if mode == "--memory-short-consent"
        || mode == "--memory-campaign-consent"
        || mode == "--memory-ui-qualification-consent"
    {
        let admission = short::prepare(path, &d, &plan)?;
        admission.predecessor(&root, &plan)?;
        if campaign_command {
            short::full_gate::require_static(&admission, &d, &root)?;
        }
        if ui_command {
            admission.references(&root)?;
        }
        return lab::enroll(
            path,
            &pinning,
            &scope,
            args,
            host::platform_default_policy(),
        );
    }
    if mode == "--memory-consent" {
        if campaign_mode {
            require_isolated_launcher(&plan.packet)?;
        }
        if let Some(source) = &plan.short_source {
            check(
                source.is_absolute()
                    && !source.starts_with(&plan.packet.root)
                    && plan.route_sha256.is_some(),
            )?;
            let options: Value = serde_json::from_slice(&required(&d, "route.json")?)?;
            check(
                options["seed_policy"] == "already_placed"
                    && options["verified_cache_rows"].as_u64() == Some(0)
                    && options.get("s21_test_drop_at").is_none()
                    && options.get("s21_failover").is_none(),
            )?;
            let row = short_row(
                &read_rows(source, 8 * 1024 * 1024)?,
                &read_rows(&plan.packet.root.join("rows.json"), 256 * 1024)?,
                &plan.packet.files["rows.json"],
            )?;
            let reads: ShortReads = serde_json::from_value(options["short_reads"].clone())?;
            check(
                reads
                    == short_reads(
                        &row,
                        &read_rows(&plan.packet.root.join("bank.json"), 512 * 1024)?,
                    )?,
            )?;
        }
        return lab::enroll(
            path,
            &pinning,
            &scope,
            args,
            host::platform_default_policy(),
        );
    }
    if mode == "--memory-grant-proof" {
        let [route] = args else {
            return Err(invalid());
        };
        check(
            plan.packet.needs_isolated_launcher() && route.to_str() == plan.route_sha256.as_deref(),
        )?;
        let session = lab::check(path, &pinning, &scope, false)?;
        let generation = session.generation.to_string();
        check(
            session.anchored
                && !marker_matches(&d, "consumed", &generation)?
                && !marker_matches(&d, "terminal", &generation)?
                && d.read("wire-request-v2.json", 512)
                    .map_err(io::Error::other)?
                    .is_none(),
        )?;
        let desktop = lab::digest(&fs::read(std::env::current_exe()?)?);
        let limits = root
            .read("lab-compute-limits-v1.json", 2048)
            .map_err(io::Error::other)?
            .map(|bytes| lab::digest(&bytes));
        let launcher = if campaign_mode {
            short::prepare(path, &d, &plan).and_then(|admission| {
                short::full_gate::require_current(
                    &admission, &d, &root, &plan, &pinning, &session,
                )?;
                admission.campaign_proof()
            })
        } else {
            require_isolated_launcher(&plan.packet).map(|()| Value::Null)
        };
        println!(
            "{}",
            json!({
                "generation": generation, "issued": session.issued, "expires": session.expires,
                "profile": session.binding, "identity": session.identity, "consent_sha256": session.receipt,
                "config": pinning, "route": plan.route_sha256, "action": plan.packet.mode, "rows": plan.packet.n,
                "input": plan.packet.files["rows.json"], "desktop": desktop, "limits": limits,
                "campaign_launcher": launcher.as_ref().ok(),
                "launcher_denial": launcher.as_ref().err().map(|error| error.to_string())
            })
        );
        return Ok(());
    }
    if matches!(
        mode.to_str(),
        Some(
            "--memory-run"
                | "--memory-owned"
                | "--memory-route-authority"
                | "--memory-traffic-reserve"
        )
    ) {
        // A direct CLI or broker call cannot bypass the launcher's isolation requirement.
        require_isolated_launcher(&plan.packet)?;
    }
    if mode == "--memory-traffic-reserve" {
        let [route, request] = args else {
            return Err(invalid());
        };
        let request = request
            .to_str()
            .filter(|value| value.len() <= 512)
            .ok_or_else(invalid)?;
        let peers: Vec<WireRequest> = serde_json::from_str(request)?;
        let short = if plan.packet.mode == SHORT {
            let options: Value = serde_json::from_slice(&required(&d, "route.json")?)?;
            serde_json::from_value::<ShortReads>(options["short_reads"].clone())?
        } else {
            ShortReads::new()
        };
        let expected: Vec<_> = match plan.packet.mode.as_str() {
            "score-three" => vec!["rog", "mac"],
            "score-four" | "score-drop" => PEERS.to_vec(),
            "score-phone" => vec!["s21"],
            SHORT => PEERS
                .into_iter()
                .filter(|name| short.contains_key(*name))
                .collect(),
            _ => return Err(invalid()),
        };
        check(
            peers
                .iter()
                .map(|item| item.peer.as_str())
                .eq(expected.iter().copied()),
        )?;
        if plan.packet.mode == SHORT {
            check(
                peers
                    .iter()
                    .all(|p| short[&p.peer].len() + 1 == p.commands as usize),
            )?;
        }
        let previous = lab::check(path, &pinning, &scope, false)?;
        let _transition = transition_lock(&d)?;
        check(!path.join("consumed").try_exists()?)?;
        let session = lab::check(path, &pinning, &scope, false)?;
        check(previous.generation == session.generation)?;
        let mut monitor = Monitor::new(path, &plan.uuid, true)?;
        monitor.coexist = coexist::Runtime::new(&session, &pinning)?;
        require_clear_duty(&root)?;
        monitor.check(true)?;
        monitor.cache_gate(lab::LabRole::Preflight)?;
        let mut available = monitor
            .governor
            .traffic_remaining(Some(kvalah_governor::Network::Lan));
        let mut limits = BTreeMap::new();
        let mut charges = Vec::with_capacity(peers.len());
        for item in &peers {
            let (options, _) = traffic_route(
                &d,
                &plan,
                route,
                OsStr::new(&item.peer),
                OsStr::new(&item.run),
            )?;
            if let Some(active) = &session.active {
                active.includes(lab::LabRole::Read, monitor.governor.policy())?;
                if options["seed_policy"] != "already_placed" {
                    active.includes(lab::LabRole::Write, monitor.governor.policy())?;
                }
            }
            available = available.min(options["traffic_limit_bytes"].as_u64().unwrap_or(u64::MAX));
            let limit = kvalah_memory_lab::planned_wire_window(item.commands)?;
            limits.insert(&item.peer, limit);
            charges.push((
                traffic_key(session.generation, &item.peer, &item.run),
                limit,
            ));
        }
        let charges: Vec<_> = charges
            .iter()
            .map(|(key, bytes)| (key.as_str(), *bytes))
            .collect();
        // This profile issues a single batch. If recording the aggregate fails
        // after this marker, the attempt stays closed and no ticket is sent.
        d.create("wire-request-v2.json", request.as_bytes())
            .map_err(io::Error::other)?;
        crate::ownership::lab_traffic::reserve_exact(&root, available, &charges)?;
        println!(
            "{}",
            json!({"limits":limits,"generation":session.generation.to_string()})
        );
        return Ok(());
    }
    if mode == "--memory-route-authority" {
        let [route] = args else {
            return Err(invalid());
        };
        let route_pin = route.to_str().ok_or_else(invalid)?;
        check(
            plan.route_sha256.as_deref() == Some(route_pin)
                && !path.join("consumed").try_exists()?,
        )?;
        let session = lab::check(path, &pinning, &scope, false)?;
        if plan.packet.mode != "score-local" {
            require_clear_duty(&root)?;
            use lab::LabRole;
            let mut monitor = Monitor::new(path, &plan.uuid, true)?;
            monitor.coexist = coexist::Runtime::new(&session, &pinning)?;
            monitor.check(true)?;
            if let Some(active) = &session.active {
                let opts: Value = serde_json::from_slice(&required(&d, "route.json")?)?;
                active.includes(LabRole::Read, monitor.governor.policy())?;
                if opts["seed_policy"] != "already_placed" {
                    active.includes(LabRole::Write, monitor.governor.policy())?;
                }
            }
            monitor.cache_gate(LabRole::Preflight)?;
        }
        let authority = required(&d, "memory-consent-v2.json")?;
        let limit_digest = lab::traffic_root(path)?
            .read("lab-compute-limits-v1.json", 2048)
            .map_err(io::Error::other)?
            .map(|bytes| lab::digest(&bytes));
        println!(
            "{}",
            json!({
                "generation": session.generation.to_string(),
                "expires": session.expires,
                "consent_sha256": lab::digest(&authority),
                "limits_sha256": limit_digest,
                "input": plan.packet.files["rows.json"],
            })
        );
        return Ok(());
    }
    let result_mode = matches!(
        mode.to_str(),
        Some(
            "--memory-short-result"
                | "--memory-campaign-result"
                | "--memory-ui-qualification-result"
        )
    );
    let archive_receipt = result_mode && matches!(args, [flag] if flag == "--archive-receipt");
    let observe_only = if mode == "--memory-observe-duty"
        || mode == "--memory-short-observe"
        || mode == "--memory-campaign-observe"
    {
        let [seconds] = args else {
            return Err(invalid());
        };
        check(plan.packet.mode.starts_with("score-") && !path.join("consumed").try_exists()?)?;
        if protected {
            short::prepare(path, &d, &plan)?;
        }
        let seconds = seconds
            .to_str()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| (1..=1_500).contains(value))
            .ok_or_else(invalid)?;
        Some(Duration::from_secs(seconds))
    } else {
        check(args.is_empty() || captured_short || archive_receipt)?;
        None
    };
    let campaign_phone_status = mode == "--memory-campaign-phone-status";
    let session = lab::check(path, &pinning, &scope, campaign_phone_status)?;
    let phone_transition = || claim_phone_transition(path, &d, &pinning, &scope, &session);
    if mode == "--memory-campaign-phone-prepare" {
        let admission = short::prepare(path, &d, &plan)?;
        return short::full_gate::prepare_phone(
            &admission,
            &d,
            &root,
            &plan,
            &pinning,
            &session,
            || {
                let _transition = phone_transition()?;
                d.create(
                    "mt013-campaign-phone-prepare-issued",
                    session.generation.to_string().as_bytes(),
                )
                .map_err(io::Error::other)
            },
        );
    }
    if mode == "--memory-ui-qualification-phone-prepare" {
        let admission = short::prepare(path, &d, &plan)?;
        let claim = || {
            let _transition = phone_transition()?;
            d.create(
                "mt013-ui-phone-prepare-issued",
                session.generation.to_string().as_bytes(),
            )
            .map_err(io::Error::other)
        };
        return short::ui_gate::prepare_phone(
            &admission,
            short::ui_gate::WindowLaunch {
                path,
                profile: &d,
                authority: &root,
                recipe: &plan,
                config: &pinning,
                session: &session,
            },
            claim,
        );
    }
    if campaign_phone_status
        || cache_phone_status
        || mode == "--memory-ui-qualification-phone-status"
    {
        let admission = short::prepare(path, &d, &plan)?;
        let status = admission.phone_status(&root, &plan, &session)?;
        let _transition = transition_lock(&d)?;
        let current = lab::check(path, &pinning, &scope, campaign_phone_status)?;
        check(current.generation == session.generation && current.receipt == session.receipt)?;
        let mut output = serde_json::to_value(&status)?;
        use kvalah_memory_lab::android_control::Status;
        match status {
            Status::SavedOutcome { outcome, original } => {
                let file = format!("mt013-s21-outcome-{}.json", session.generation);
                keep_phone_record(&d, &file, &original)?;
                output["outcome_sha256"] = json!(lab::digest(&original));
                output["scope"] =
                    json!({"generation":session.generation.to_string(),"route":plan.route_sha256});
                output["signed_wire"] = match kvalah_memory_lab::android_wire::verify(
                    &outcome,
                    &admission.phone_wire_anchors()?,
                ) {
                    Ok(wire) => json!({"verified": true, "observation": wire}),
                    Err(error) => json!({"verified": false, "reason": error.to_string()}),
                };
            }
            Status::SignedObservation { original, .. } if !cache_phone_status => {
                let generation = session.generation.to_string();
                let publish = lab::check(path, &pinning, &scope, false).is_ok_and(|live| {
                    live.generation == session.generation && live.receipt == session.receipt
                }) && !marker_matches(&d, "mt013-phone-start-issued", &generation)?
                    && !marker_matches(&d, "short-network-consumed", &generation)?
                    && !marker_matches(&d, "consumed", &generation)?;
                let member = if campaign_phone_status {
                    "readiness-s21.json"
                } else {
                    "ui-readiness-s21.json"
                };
                keep_phone_readiness(&d, member, &original, publish)?;
                output["observation_sha256"] = json!(lab::digest(&original));
                output["ready_input_recorded"] = json!(publish);
            }
            _ => {}
        }
        println!("{output}");
        return Ok(());
    }
    if matches!(
        mode.to_str(),
        Some("--memory-ui-qualification-phone-refresh" | "--memory-campaign-phone-refresh")
    ) {
        let _transition = transition_lock(&d)?;
        let current = lab::check(path, &pinning, &scope, false)?;
        check(
            current.generation == session.generation
                && current.receipt == session.receipt
                && !path.join("short-network-consumed").try_exists()?
                && !path.join("consumed").try_exists()?
                && !path.join("mt013-phone-start-issued").try_exists()?,
        )?;
        let admission = short::prepare(path, &d, &plan)?;
        admission.refresh_phone_observation(&root, &plan, &current)?;
        println!(
            "{}",
            json!({"generation": current.generation.to_string(), "refresh_submitted": true})
        );
        return Ok(());
    }
    let ui_observation = mode == "--memory-ui-qualification-observe";
    let ui_window = mode == "--memory-ui-qualification-observe-window";
    let stop_window = mode == "--memory-short-ui-stop-observe";
    if matches!(
        mode.to_str(),
        Some(
            "--memory-ui-qualification-observation-request"
                | "--memory-ui-qualification-review-readiness"
        )
    ) {
        let _transition = transition_lock(&d)?;
        let current = lab::check(path, &pinning, &scope, false)?;
        check(
            current.generation == session.generation
                && current.receipt == session.receipt
                && !path.join("short-network-consumed").try_exists()?
                && !path.join("consumed").try_exists()?,
        )?;
        let admission = short::prepare(path, &d, &plan)?;
        return if mode == "--memory-ui-qualification-observation-request" {
            short::ui_gate::request(&admission, &root, &plan, &pinning, &current)
        } else {
            short::ui_gate::review(
                &admission,
                &short::ui_gate::WindowLaunch {
                    path,
                    profile: &d,
                    authority: &root,
                    recipe: &plan,
                    config: &pinning,
                    session: &current,
                },
            )
        };
    }
    if mode == "--memory-campaign-observation-request"
        || mode == "--memory-campaign-assemble-readiness"
    {
        check(args.is_empty())?;
        let _transition = transition_lock(&d)?;
        let current = lab::check(path, &pinning, &scope, false)?;
        check(
            current.generation == session.generation
                && !marker_matches(
                    &d,
                    "short-network-consumed",
                    &current.generation.to_string(),
                )?
                && !marker_matches(&d, "consumed", &current.generation.to_string())?,
        )?;
        let admission = short::prepare(path, &d, &plan)?;
        return if mode == "--memory-campaign-observation-request" {
            short::full_gate::observation_request(&admission, &d, &root, &plan, &pinning, &current)
        } else {
            short::full_gate::assemble_readiness(&admission, &d, &root, &plan, &pinning, &current)
        };
    }
    if mode == "--memory-campaign-phone-start" {
        check(std::env::current_dir()?.canonicalize()? == path.canonicalize()?)?;
        drop(phone_transition()?);
        let admission = short::prepare(path, &d, &plan)?;
        return short::full_gate::start_phone(
            &admission,
            &d,
            &root,
            &plan,
            &pinning,
            &session,
            || {
                let lock = phone_transition()?;
                require_clear_duty(&root)?;
                Ok(lock)
            },
        );
    }
    if result_mode {
        let _transition = archive_receipt.then(|| transition_lock(&d)).transpose()?;
        if archive_receipt {
            let current = lab::check(path, &pinning, &scope, false)?;
            check(current.generation == session.generation && current.receipt == session.receipt)?;
        }
        let binding = short::binding(&d, &plan, &pinning, &session)?;
        let receipt = short::replay(&root, &d, &binding, archive_receipt)?
            .ok_or_else(|| io::Error::other("no accepted short CUDA result"))?;
        println!("{receipt}");
        return Ok(());
    }
    let ui_run = mode == "--memory-ui-qualification-run";
    let ui_owned = mode == "--memory-ui-qualification-owned";
    let stop_window_requested = (mode == "--memory-short-run" || mode == "--memory-short-owned")
        && d.read(
            &format!(
                "{}-request.json",
                short::ui_gate::stop_window::name(session.generation)
            ),
            4096,
        )
        .map_err(io::Error::other)?
        .is_some();
    let capture_protected =
        campaign_command || captured_short || ui_run || ui_owned || stop_window_requested;
    let ui_launch = || short::ui_gate::WindowLaunch {
        path,
        profile: &d,
        authority: &root,
        recipe: &plan,
        config: &pinning,
        session: &session,
    };
    if ui_run
        || mode == "--memory-run"
        || mode == "--memory-short-run"
        || mode == "--memory-campaign-run"
    {
        check(!windows::attached()?)?;
        let mut campaign_phone_launch = None;
        let binding = if protected {
            let binding = short::binding(&d, &plan, &pinning, &session)?;
            let consumed = marker_matches(&d, "consumed", &binding.generation)?;
            if pinned_capture && consumed {
                let receipt = short::replay(&root, &d, &binding, false)?.ok_or_else(|| {
                    io::Error::other("protected invocation consumed; accepted receipt unconfirmed")
                })?;
                println!(
                    "{}",
                    json!({"launched_by_invocation":false, "receipt":receipt})
                );
                return Ok(());
            }
            check(!consumed)?;
            let admission = short::prepare(path, &d, &plan)?;
            admission.references(&root)?;
            if campaign_command {
                check(marker_matches(
                    &d,
                    "mt013-phone-start-issued",
                    &binding.generation,
                )?)?;
            }
            if !ui_run {
                if stop_window_requested {
                    short::ui_gate::stop_window::armed(&admission, &ui_launch())?;
                }
                admission.authorize(&root, &plan, &session)?;
            }
            if campaign_command {
                campaign_phone_launch = Some(
                    short::full_gate::require_started(
                        &admission, &d, &root, &plan, &pinning, &session,
                    )?
                    .sources,
                );
            }
            Some(binding)
        } else {
            None
        };
        let mut owned = Command::new(std::env::current_exe()?);
        owned.arg(path).arg(if campaign_command {
            "--memory-campaign-owned"
        } else if ui_run {
            "--memory-ui-qualification-owned"
        } else if protected {
            "--memory-short-owned"
        } else {
            "--memory-owned"
        });
        if captured_short {
            owned.arg("--native-capture");
            if before_owner_probe {
                owned.arg("--stop-before-owner");
            }
        }
        if !plan.packet.mode.starts_with("score-") {
            return check(windows::supervise(path, owned)?);
        }
        let mut capture = if capture_protected {
            let binding = binding.as_ref().ok_or_else(invalid)?;
            let capture = short::capture::CampaignCapture::begin(
                &d,
                binding,
                campaign_phone_launch.as_ref(),
            )?;
            capture.attach(&mut owned)?;
            Some(capture)
        } else {
            None
        };
        let ui_observer = if ui_run {
            let started = (|| -> io::Result<_> {
                let admission = short::prepare(path, &d, &plan)?;
                let launch = ui_launch();
                let observer = short::ui_gate::active_window(&admission, &launch)?;
                let check_current = || {
                    let current = lab::check(path, &pinning, &scope, false)?;
                    check(
                        current.generation == session.generation
                            && current.receipt == session.receipt
                            && !path.join("short-network-consumed").try_exists()?
                            && !path.join("consumed").try_exists()?,
                    )
                };
                short::ui_gate::start_phone(&admission, &launch, check_current)?;
                Ok(observer)
            })();
            match started {
                Ok(observer) => Some(observer),
                Err(error) => {
                    if let Some(capture) = capture.take()
                        && let Err(recording) =
                            capture.record_prelaunch_refusal("ui-admission", &error)
                    {
                        eprintln!("UI admission capture failed: {recording}");
                    }
                    return Err(error);
                }
            }
        } else {
            None
        };
        let mut milestones = Vec::with_capacity(4);
        let supervised = windows::supervise_with_observations(
            path,
            owned,
            |authority, generation, lifetime| {
                if let Some(units) = duty::reconcile_drained(authority, generation, lifetime)? {
                    eprintln!(
                        "{}",
                        json!({"event":"mt01_duty_reconciled_by_supervisor","generation":generation,
                           "tree_empty":true,"remaining_percent_ms":units})
                    );
                }
                Ok(())
            },
            |stage, pid, generation, exit| {
                if let Some(capture) = &capture {
                    let at = kvalah_platform::appcontainer::monotonic_ns();
                    milestones.push((stage, pid, generation, exit, at));
                    if stage == "quiescent" {
                        // The child is drained. Preserve that fact before quota reconciliation.
                        capture.record_owner_stages(milestones.drain(..));
                    }
                }
            },
        );
        if let Some(capture) = &capture {
            capture.record_owner_stages(milestones);
            let observed = capture.record_supervisor(&supervised);
            if supervised.is_ok() {
                observed?;
            } else if let Err(error) = observed {
                eprintln!("campaign capture annotation failed: {error}");
            }
        }
        check(supervised?)?;
        if let Some(binding) = binding {
            let _terminal = transition_lock(&d)?;
            let current = lab::check(path, &pinning, &scope, false)?;
            check(current.generation == session.generation && current.receipt == session.receipt)?;
            let scoring_session = short::publish(&root, &d, &binding, capture_protected)?;
            if plan.packet.mode == SHORT_CACHE
                && let Some(capture) = &capture
                && let Err(error) = capture.record_traffic_idle(&root)
            {
                eprintln!(
                    "accepted CUDA receipt is durable, idle authority capture failed: {error}"
                );
            }
            if let Some(observer) = ui_observer {
                observer.finish(&scoring_session)?;
            }
            if pinned_capture {
                let receipt = short::replay(&root, &d, &binding, false)?.ok_or_else(invalid)?;
                println!(
                    "{}",
                    json!({"launched_by_invocation":true, "receipt":receipt})
                );
            }
        }
        return Ok(());
    }
    let short_probe = mode == "--memory-short-probe";
    let short_preflight = matches!(
        mode.to_str(),
        Some(
            "--memory-short-preflight"
                | "--memory-campaign-preflight"
                | "--memory-ui-qualification-preflight"
        )
    );
    let campaign_readiness = mode == "--memory-campaign-readiness";
    let transfer_only = short_probe
        || short_preflight
        || cache_phone_start
        || campaign_readiness
        || ui_observation
        || ui_window
        || stop_window
        || mode == "--memory-short-deliver";
    if ui_owned || mode == "--memory-short-owned" || mode == "--memory-campaign-owned" {
        windows::require_verified_parent()?;
    } else {
        check(
            transfer_only
                || observe_only.is_some()
                || (mode == "--memory-owned" && windows::attached()?),
        )?;
    }
    if protected {
        check(!marker_matches(
            &d,
            "consumed",
            &session.generation.to_string(),
        )?)?;
    }
    let short_binding = if protected && !transfer_only && observe_only.is_none() {
        Some(short::binding(&d, &plan, &pinning, &session)?)
    } else {
        None
    };
    let activity = coexist::Runtime::new(&session, &pinning)?;
    let wall_seconds = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|epoch| epoch.as_secs())
            .map_err(|_| invalid())
    };
    let now_wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| invalid())?;
    let remaining = Duration::from_secs(session.expires)
        .checked_sub(now_wall)
        .ok_or_else(invalid)?;
    let deadline = Instant::now().checked_add(remaining).ok_or_else(invalid)?;
    let location = path.to_owned();
    let active = session.active.clone();
    let receipt = session.receipt.clone();
    let active_config = pinning.clone();
    let campaign_approval = if campaign_command {
        Some(short::full_gate::approval_liveness(&d, &root, &plan)?)
    } else {
        None
    };
    let before_owner_stop = before_owner_probe
        .then(|| d.try_clone())
        .transpose()
        .map_err(io::Error::other)?;
    let active_scope = scope.clone();
    let live = move || {
        if let Some(profile) = &before_owner_stop
            && profile
                .read("revoked", 64)
                .map_err(io::Error::other)?
                .as_deref()
                == Some(b"mt01")
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                BeforeOwnerStop,
            ));
        }
        if let Some(approval) = &campaign_approval {
            approval()?;
        }
        let current = lab::check(&location, &active_config, &active_scope, false)?;
        let now = wall_seconds()?;
        check(
            Instant::now() < deadline
                && session.generation == current.generation
                && current.expires == session.expires
                && current.active == active
                && current.receipt == receipt
                && now + 15 < current.expires,
        )
    };
    live()?;
    let mut monitor = Monitor::new(path, &plan.uuid, true)?;
    monitor.memory_guard = Some(Box::new(live));
    monitor.memory_generation = Some(session.generation);
    monitor.memory_deadline = Some(deadline);
    monitor.coexist = activity;
    if before_owner_probe {
        return observe_stop_before_owner(&mut monitor, &d, &root, &session, &pinning);
    }
    let mut ui_scorer_cpu = None;
    if plan.packet.mode.starts_with("score-") {
        let authority = &root;
        if observe_only.is_some()
            || matches!(
                plan.packet.mode.as_str(),
                "score-local" | "score-target" | "score-donor"
            )
        {
            observe_duty_window(&mut monitor, authority, observe_only)?;
        } else {
            // Peers may already have opened. Do not wait out new debt or keep
            // those sessions alive while the host is unable to admit compute.
            require_clear_duty(authority)?;
            if transfer_only {
                monitor.cache_gate(lab::LabRole::Preflight)?;
            } else {
                monitor.check(true)?;
            }
        }
    }
    if observe_only.is_some() {
        return monitor.finish_memory_gpu();
    }

    if protected {
        let admission = short::prepare(path, &d, &plan)?;
        let generation = session.generation.to_string();
        monitor.memory_guard.as_ref().ok_or_else(invalid)?()?;
        if ui_owned {
            check(marker_matches(&d, "mt013-phone-start-issued", &generation)?)?;
            let launch = ui_launch();
            short::ui_gate::current(&admission, &launch)?;
            let mut observer = short::ui_gate::active_window(&admission, &launch)?;
            ui_scorer_cpu = Some(observer.scorer_cpu(monitor.governor.policy().cpu_target_pct)?);
            monitor.ui_permit = Some(Box::new(move |row, session, guard| {
                observer.before_row(row, session, guard)
            }));
        }
        if stop_window_requested {
            let observer = short::ui_gate::stop_window::armed(&admission, &ui_launch())?;
            ui_scorer_cpu = Some(observer.scorer_cpu(monitor.governor.policy().cpu_target_pct)?);
            monitor.ui_stop = Some(Box::new(move |session, guard| {
                observer.trigger(session, guard)
            }));
        }
        if stop_window {
            let (cpu, _) = short::ui_gate::cpu_shares(monitor.governor.policy().cpu_target_pct)?;
            monitor.finish_memory_gpu()?;
            return short::ui_gate::stop_window::observe(
                &admission,
                ui_launch(),
                cpu,
                monitor.memory_guard.as_deref().ok_or_else(invalid)?,
                || request_stop(path, &d, &pinning, &scope, Some(session.generation), true),
            );
        }
        if ui_window {
            let (cpu, _) = short::ui_gate::cpu_shares(monitor.governor.policy().cpu_target_pct)?;
            monitor.finish_memory_gpu()?;
            return short::ui_gate::capture_window(
                &admission,
                short::ui_gate::WindowLaunch {
                    path,
                    profile: &d,
                    authority: &root,
                    recipe: &plan,
                    config: &pinning,
                    session: &session,
                },
                cpu,
                monitor.memory_guard.as_deref().ok_or_else(invalid)?,
            );
        }
        if campaign_readiness || ui_observation {
            monitor.cache_gate(lab::LabRole::Read)?;
            let traffic = monitor
                .governor
                .traffic_remaining(Some(kvalah_governor::Network::Lan));
            check(std::env::current_dir()?.canonicalize()? == path.canonicalize()?)?;
            monitor.finish_memory_gpu()?;
            if ui_observation {
                let _transition = transition_lock(&d)?;
                monitor.memory_guard.as_ref().ok_or_else(invalid)?()?;
                check(
                    !path.join("short-network-consumed").try_exists()?
                        && !path.join("consumed").try_exists()?,
                )?;
                return short::ui_gate::observe(
                    &admission, &root, &plan, &pinning, &session, traffic,
                );
            }
            return short::full_gate::observe_local(
                &admission, &d, &root, &plan, &pinning, &session, traffic,
            );
        }
        if campaign_command && short_preflight {
            short::full_gate::require_static(&admission, &d, &root)?;
        }
        let references = if transfer_only {
            None
        } else {
            Some(admission.references(&root)?)
        };
        let saved = admission.reuse(&d, &plan, &generation)?;
        if short_preflight || cache_phone_start {
            admission.predecessor(&root, &plan)?;
        } else if !transfer_only || saved.is_none() {
            if campaign_command {
                check(marker_matches(&d, "mt013-phone-start-issued", &generation)?)?;
            }
            admission.authorize(&root, &plan, &session)?;
        }
        let campaign_start = (campaign_command && !short_preflight)
            .then(|| {
                short::full_gate::require_started(&admission, &d, &root, &plan, &pinning, &session)
            })
            .transpose()?;
        if transfer_only || saved.is_none() {
            let cpu = if let Some(cpu) = ui_scorer_cpu {
                cpu
            } else if ui_command {
                short::ui_gate::cpu_shares(monitor.governor.policy().cpu_target_pct)?.1
            } else {
                monitor.governor.policy().cpu_target_pct
            };
            let traffic = monitor
                .governor
                .traffic_remaining(Some(kvalah_governor::Network::Lan));
            let mut guard = |role| {
                monitor.memory_guard.as_ref().ok_or_else(invalid)?()?;
                monitor.cache_gate(role)
            };
            if short_preflight || cache_phone_start {
                let reservations =
                    short::preflight(path, &admission, &mut guard, (cpu, traffic), &generation)?;
                if cache_phone_start {
                    check(saved.is_none() && !windows::attached()?)?;
                    admission.references(&root)?;
                    monitor.check(true)?;
                    monitor.finish_memory_gpu()?;
                    let claim = || {
                        let _transition = transition_lock(&d)?;
                        monitor.memory_guard.as_ref().ok_or_else(invalid)?()?;
                        check(
                            !path.join("short-network-consumed").try_exists()?
                                && !path.join("consumed").try_exists()?,
                        )?;
                        require_clear_duty(&root)?;
                        admission.predecessor(&root, &plan)?;
                        d.create("mt013-cache-phone-start-issued", generation.as_bytes())
                            .map_err(io::Error::other)
                    };
                    let submitted = admission.qualify_cache_phone(&root, &plan, &session, claim)?;
                    println!("{}", json!({"generation":generation,"submitted":submitted}));
                    return Ok(());
                }
                let output = if ui_command {
                    json!({
                        "ui_qualification_preflight":true,"generation":generation,
                        "scope":kvalah_memory_lab::ui_qualification::EXECUTOR_SCOPE,
                        "registration":kvalah_memory_lab::ui_qualification::REGISTERED_ADDENDUM,
                        "consent_sha256":session.receipt,"config":pinning,"route":plan.route_sha256,
                        "rows":plan.packet.n,"parallel_reservations":reservations,
                        "product_network_opened":false,"cuda_dispatched":false,
                    })
                } else {
                    json!({"short_transfer_ready":true,"generation":generation,"parallel_reservations":reservations})
                };
                monitor.finish_memory_gpu()?;
                println!("{output}");
                return Ok(());
            }
            if ui_owned {
                short::ui_gate::current(&admission, &ui_launch())?;
            }
            short::execute(
                path,
                &d,
                &admission,
                &plan,
                &mut guard,
                (cpu, traffic),
                short::TransferAttempt {
                    session: &session,
                    config_pin: &pinning,
                    deadline,
                    probe: short_probe,
                    capture: capture_protected,
                    campaign_start: campaign_start.as_ref(),
                },
            )?;
        }
        if transfer_only {
            return monitor.finish_memory_gpu();
        }
        require_clear_duty(&root)?;
        let proof = match saved {
            Some(proof) => proof,
            None => admission
                .reuse(&d, &plan, &generation)?
                .ok_or_else(invalid)?,
        };
        short::require_cuda_bind(&plan.packet.root, &plan.packet.mode, plan.packet.n)?;
        monitor.short_score = Some(kvalah_memory_lab::short_campaign::ScoreFrames::new(
            proof,
            references.ok_or_else(invalid)?,
        )?);
    }

    let python = kvalah_platform::interpreter(&plan.python)?;
    check(lab::digest(&fs::read(&python)?) == PYTHON)?;
    let guard = monitor.memory_guard.as_ref().ok_or_else(invalid)?;
    check(runtime_pin(&plan.runtime, guard)? == RUNTIME)?;
    let cuda_binary = if protected {
        monitor.gpu_phase = super::super::GpuPhase::AfterPagesBeforeCudaFrame;
        Some(fragment::digest_file(&plan.runtime.join("pythonw.exe"))?)
    } else {
        None
    };
    monitor.next_share(true)?;
    let reserve = (monitor.governor.policy().min_free_vram_gib * 1073741824.).ceil() as u64;
    let donor = plan.packet.files["model.safetensors"] == DONOR;
    let required = if donor {
        3554214621u64 - 2 * 466747392 + (1625 + 4) * 3072 + (768u64 << 20)
    } else {
        988097824 + (768u64 << 20)
    };
    if monitor.sample()?.free_bytes < reserve + required {
        return Err(io::Error::other("MT01 placement exceeds available VRAM"));
    }
    let policy = monitor.governor.policy();
    let cuda_cpu_pct = ui_scorer_cpu.unwrap_or(policy.cpu_target_pct);
    check(
        policy.gpu_target_pct <= 25
            && policy.cpu_target_pct <= 25
            && monitor.governor.remaining_wall_ms() > 120000,
    )?;
    let train = plan.packet.mode == "fit";
    let role = if train { "train" } else { "evaluate" };
    let kernel = if protected {
        let file = plan
            .packet
            .root
            .parent()
            .ok_or_else(invalid)?
            .join("short-kernel.py");
        use std::io::Write;
        let mut output = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&file)?;
        output.write_all(KERNEL.as_bytes())?;
        output.sync_all()?;
        format!(
            "from pathlib import Path\nimport hashlib\nf = Path({})\nb = f.read_bytes()\nif hashlib.sha256(b).hexdigest() != {:?}: raise RuntimeError('kernel pin')\nexec(compile(b,str(f),'exec'))",
            serde_json::to_string(&file)?,
            lab::digest(KERNEL.as_bytes())
        )
    } else {
        KERNEL.to_owned()
    };
    let packet = serde_json::to_string(&plan.packet)?;
    let legacy = (!protected).then(|| {
        let mut command = Command::new(python);
        command
            .args([
                "-I",
                "-B",
                "-S",
                "-u",
                "-c",
                LAUNCH,
                &plan.package,
                &plan.sid,
            ])
            .arg(&plan.runtime)
            .arg(&kernel)
            .arg(&packet)
            .arg(role)
            .args(&plan.excluded)
            .env("CUDA_VISIBLE_DEVICES", &plan.uuid)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    });
    let predictions_capture = if campaign_command {
        Some(
            d.child(
                &short::capture::directory_name(&session.generation.to_string()),
                false,
            )
            .map_err(io::Error::other)?,
        )
    } else {
        None
    };
    let owner = WorkerOwnership::with_source(path.to_owned(), Some("desktop".into()));
    monitor.check(true)?;
    let dispatch = transition_lock(&d)?;
    monitor.recent_memory_gpu()?;
    let mut permit = Box::new(owner.take(if train {
        Workload::Training
    } else {
        Workload::Evaluation
    })?);
    monitor.gpu_owner_acquired = true;
    drop(dispatch);
    // No child or dispatch marker can exist until these observed waits finish.
    // A cancelled wait therefore has a positive proof of local quiescence.
    let mut qualification_owner = None;
    let prepare = (|| {
        if plan.packet.mode.starts_with("score-") {
            let (authority, generation) = permit.memory_score_authority()?;
            if capture_protected && plan.packet.mode == SHORT_CACHE {
                qualification_owner = Some(generation);
            }
            let debt = duty::Duty::take(authority, generation)?;
            if debt.remaining() != 0 {
                // Another job may have entered between our last idle sample
                // and acquiring this owner. The new balance remains binding.
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "MT01 duty changed before admission",
                ));
            }
            monitor.duty = Some(debt);
        }
        monitor.check(true)?;
        let commit = transition_lock(&d)?;
        monitor.recent_memory_gpu()?;
        let cap = monitor.current_duty_share();
        if monitor.duty.is_some() {
            check(cap > 0)?;
        }
        Ok::<_, io::Error>((commit, cap))
    })();
    // The outer supervisor releases a reserved owner after checking its Job.
    let (dispatch, cap) = prepare?;
    let dispatch_started = Instant::now();
    let mut child = start_process(
        || {
            d.create("consumed", session.generation.to_string().as_bytes())
                .map_err(io::Error::other)
        },
        || permit.before_dispatch(),
        monitor.duty.as_mut(),
        || match legacy {
            Some(command) => Ok(Scorer::Legacy(OwnedProcess::spawn(command)?)),
            None => Ok(Scorer::Native(short::cuda::Worker::start(
                short::cuda::Launch {
                    package: &plan.package,
                    sid_pin: &plan.sid,
                    runtime: &plan.runtime,
                    image_pin: cuda_binary.as_deref().ok_or_else(invalid)?,
                    script: &kernel,
                    packet: &packet,
                    denied: &plan.excluded,
                    uuid: &plan.uuid,
                    cpu: cuda_cpu_pct,
                    rows: u32::try_from(plan.packet.n).map_err(io::Error::other)?,
                    deadline,
                    predictions_capture,
                    stop_progress_generation: (capture_protected && plan.packet.mode == SHORT)
                        .then_some(session.generation),
                },
            )?)),
        },
    )?;
    if capture_protected {
        eprintln!(
            "{}",
            json!({
                "event":"mt013-cuda-supervisor-spawned",
                "generation":session.generation.to_string(),
                "pid":child.pid(),
                "scorer_parent":child.scoring_parent(),
                "native_isolation":protected,
                "parent":std::process::id(),
                "elapsed_ns": dispatch_started.elapsed().as_nanos().to_string(),
            }),
        );
    }
    monitor.initial_dispatch = monitor.duty.as_ref().map(|_| cap);
    drop(dispatch);
    monitor.gpu_phase = super::super::GpuPhase::CudaExecution;
    let campaign_rows = if capture_protected {
        Some(u32::try_from(plan.packet.n).map_err(io::Error::other)?)
    } else {
        None
    };
    if let Err(error) = child.drive(&mut monitor, role, campaign_rows) {
        if let Some(duty) = &mut monitor.duty
            && duty.has_pending_dispatch()
        {
            let stopped = child.terminate().and_then(|status| check(status.is_some()));
            let charged = stopped.and_then(|()| duty.account_drained_dispatch(Instant::now()));
            match charged {
                Ok(units) => eprintln!(
                    "{}",
                    json!({"event":"mt01_duty_settled_after_drain","tree_empty":true,
                          "remaining_percent_ms":units}),
                ),
                Err(cleanup) => {
                    return Err(io::Error::other(format!(
                        "{error}. Duty settlement: {cleanup}"
                    )));
                }
            }
        } else if protected
            && let Err(cleanup) = child.terminate().and_then(|status| check(status.is_some()))
        {
            return Err(io::Error::other(format!(
                "{error}. CUDA Job cleanup: {cleanup}"
            )));
        }
        // The outer job supervisor keeps responsibility for the daily debit
        // and the resource fence, including errors during termination.
        return Err(error);
    }
    let then = Instant::now();
    let scorer_parent = child.scoring_parent().ok_or_else(invalid)?;
    let exit = loop {
        if let Some(end) = child.try_wait()? {
            break end;
        }
        check(then.elapsed() < Duration::from_secs(8))?;
        std::thread::sleep(Duration::from_millis(25));
    };
    child.drain(Duration::from_secs(5))?;
    let diagnostics = monitor.finish_campaign_diagnostics()?;
    monitor.finish_memory_gpu()?;
    monitor
        .governor
        .settle_local_elapsed(preparation::moment(monitor.started));
    preparation::save_ledger(path, &monitor.governor).map_err(|_| invalid())?;
    permit.quiesced()?;
    if let Some(owner_generation) = qualification_owner
        && let Err(error) = short::capture::record_compute_release(
            &d,
            &session.generation.to_string(),
            owner_generation,
        )
    {
        eprintln!("qualification compute release capture failed: {error}");
    }
    check(exit.success())?;
    let _commit = transition_lock(&d)?;
    monitor.memory_guard.as_ref().ok_or_else(invalid)?()?;
    if let Some(binding) = short_binding {
        let scored = monitor.short_score.take().ok_or_else(invalid)?.finish()?;
        if capture_protected {
            let capture = d
                .child(&short::capture::directory_name(&binding.generation), false)
                .map_err(io::Error::other)?;
            short::capture::record_cuda_launcher(&capture, &diagnostics)?;
        }
        let witness = kvalah_memory_lab::cuda_evidence::verify(
            &diagnostics,
            &scored,
            &kvalah_memory_lab::cuda_evidence::LauncherBinding {
                parent_pid: scorer_parent,
                binary_sha256: cuda_binary.ok_or_else(invalid)?,
                sid_sha256: plan.sid.clone(),
                cpu_pct: cuda_cpu_pct,
            },
        )?;
        eprintln!(
            "{}",
            json!({
                "event":"mt013-isolation-observation","role":"cuda",
                "generation":session.generation.to_string(),"pid":scored.pid,
                "supervised_launcher_pid":scorer_parent,"supervised_cuda":witness,
                "session":scored.session,"local_job_empty":true,
                "fragment_read":scored.rows.first().map(|row| &row["fragment_read"]),
                "terminal":scored.terminal,"boot_ms":kvalah_platform::kernel_uptime_ms(),
            }),
        );
        short::write_scored(&root, &d, binding, scored)?;
    }
    d.create("terminal", session.generation.to_string().as_bytes())
        .map_err(io::Error::other)
}

fn start_process<T>(
    consume: impl FnOnce() -> io::Result<()>,
    dispatch: impl FnOnce() -> io::Result<()>,
    duty: Option<&mut duty::Duty>,
    spawn: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    consume()?;
    dispatch()?;
    if let Some(duty) = duty {
        duty.reserve(0)?;
    }
    spawn()
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn only_the_launch_boundary_can_leave_a_duty_reservation() -> io::Result<()> {
        for fail_at in 0..3 {
            let temp = tempfile::tempdir()?;
            let open = || Directory::open(temp.path()).map_err(io::Error::other);
            let mut duty = duty::Duty::take(open()?, 1)?;
            let next = Cell::new(0);
            let stage = || {
                let current = next.get();
                next.set(current + 1);
                if current == fail_at {
                    Err(io::Error::other("injected startup failure"))
                } else {
                    Ok(())
                }
            };
            assert!(start_process(stage, stage, Some(&mut duty), stage).is_err());
            assert_eq!(next.get(), fail_at + 1);
            assert_eq!(duty.has_pending_dispatch(), fail_at == 2);
            drop(duty);
            if fail_at == 2 {
                assert!(duty::Duty::take(open()?, 2).is_err());
                assert_eq!(
                    duty::reconcile_drained(&open()?, 1, Some(Duration::from_millis(5)))?,
                    Some(500)
                );
                assert_eq!(duty::reconcile_drained(&open()?, 1, None)?, None);
            }
            assert_eq!(
                duty::Duty::take(open()?, 2)?.remaining(),
                if fail_at == 2 { 500 } else { 0 }
            );
        }
        Ok(())
    }
}

fn duty_memory_sample(result: io::Result<bool>) -> io::Result<Option<bool>> {
    match result {
        Ok(eligible) => Ok(Some(eligible)),
        Err(error)
            if error
                .get_ref()
                .is_some_and(|cause| cause.is::<MemoryReserve>()) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn observe_stop_before_owner(
    monitor: &mut Monitor,
    profile: &Directory,
    authority: &Directory,
    session: &lab::Session,
    config: &str,
) -> io::Result<()> {
    let idle_fence = || {
        crate::ownership::memory_idle_observation(authority, Ok)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "before-owner Stop needs an idle resource fence",
            )
        })
    };
    let generation = session.generation.to_string();
    let mut waiting = None;
    let result = monitor.next_share_with_wait(true, || {
        let fence = idle_fence()?;
        let at = kvalah_platform::appcontainer::monotonic_ns()?;
        eprintln!(
            "{}",
            json!({
                "event":"mt013-before-owner-waiting", "generation":generation, "config":config,
                "consent":session.receipt,"pid":std::process::id(),"fence_generation":fence,
                "boot_ms":kvalah_platform::kernel_uptime_ms(),"qpc_ns":at.to_string(),
            })
        );
        waiting = Some(fence);
        Ok(())
    });
    if let Some(fence) = waiting {
        let close = (|| -> io::Result<()> {
            let at = kvalah_platform::appcontainer::monotonic_ns()?;
            let revoked = result.as_ref().is_err_and(|error| {
                error
                    .get_ref()
                    .is_some_and(|cause| cause.is::<BeforeOwnerStop>())
            });
            let current_fence = idle_fence()?;
            let consumed = marker_matches(profile, "consumed", &generation)?
                || marker_matches(profile, "short-network-consumed", &generation)?;
            eprintln!(
                "{}",
                json!({
                    "event":"mt013-before-owner-wait-ended","generation":generation,"config":config,
                    "consent":session.receipt,"pid":std::process::id(),"fence_generation":current_fence,
                    "boot_ms":kvalah_platform::kernel_uptime_ms(),"qpc_ns":at.to_string(),
                    "revocation_observed":revoked,
                    "ownership_unchanged":fence==current_fence,"consumed":consumed,
                })
            );
            Ok(())
        })();
        if let Err(error) = close {
            eprintln!("before-owner Stop witness could not be closed: {error}");
        }
    }
    result.and_then(|_| {
        Err(io::Error::other(
            "Governor became eligible before a before-owner Stop was observed",
        ))
    })
}

fn observe_duty_window(
    monitor: &mut Monitor,
    authority: &Directory,
    observe_only: Option<Duration>,
) -> io::Result<()> {
    let window = observe_only.unwrap_or(Duration::from_secs(1_500));
    let at = |monitor: &Monitor| preparation::moment(monitor.started).monotonic_ms;
    let mut observer = duty::IdleDuty::default();
    let initial = observer.poll(authority, at(monitor), None)?;
    if initial.as_ref().is_some_and(|state| state.remaining == 0) && observe_only.is_none() {
        return Ok(());
    }
    eprintln!(
        "{}",
        json!({"event":"mt01_idle_duty_started","owner_acquired":false,
               "remaining_percent_ms":initial.map(|state|state.remaining)})
    );
    let mut samples = 0u64;
    let mut credited = 0u64;
    let mut waiting_for_memory = false;
    let result = (|| {
        while monitor.started.elapsed() < window {
            let capacity = duty_memory_sample(monitor.ready(true))?;
            let unavailable = capacity.is_none();
            if unavailable != waiting_for_memory {
                waiting_for_memory = unavailable;
                eprintln!(
                    "{}",
                    json!({"event":"mt01_idle_duty_memory",
                           "reserve_available":!unavailable,"owner_acquired":false})
                );
            }
            // A failed reserve check contributes a real zero sample. Keep the
            // original consent window and do not acquire the compute owner.
            let cap = if capacity == Some(true) {
                monitor.current_duty_share()
            } else {
                0
            };
            if let Some(state) = observer.poll(authority, at(monitor), Some(cap))? {
                samples += 1;
                credited += state.credited;
                if state.credited != 0 {
                    eprintln!(
                        "{}",
                        json!({"event":"mt01_idle_duty_checkpoint","fence_generation":state.fence,
                               "credited_percent_ms":state.credited,"remaining_percent_ms":state.remaining,
                               "sample_cap":cap})
                    );
                }
                if state.remaining == 0 {
                    return Ok(());
                }
            }
            std::thread::sleep(Duration::from_millis(60));
        }
        if observe_only.is_some() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "MT01 duty needs another authorized window",
            ))
        }
    })();
    let final_observation = observer.poll(authority, at(monitor), None);
    match final_observation {
        Ok(end) => {
            if let Some(state) = &end {
                credited += state.credited;
            }
            eprintln!(
                "{}",
                json!({"event":"mt01_idle_duty_finished","owner_acquired":false,"samples":samples,
                       "credited_percent_ms":credited,"remaining_percent_ms":end.map(|state|state.remaining)})
            );
            result
        }
        Err(checkpoint) => match result {
            Ok(()) => Err(checkpoint),
            Err(error) => Err(io::Error::other(format!(
                "{error}. Duty checkpoint: {checkpoint}"
            ))),
        },
    }
}

fn require_clear_duty(authority: &Directory) -> io::Result<()> {
    if duty::IdleDuty::default()
        .poll(authority, 0, None)?
        .is_some_and(|state| state.remaining == 0)
    {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        "MT01 duty or ownership prevents network preparation",
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRequest {
    peer: String,
    run: String,
    commands: u32,
}

fn traffic_key(generation: u64, peer: &str, run: &str) -> String {
    format!("client/{generation:016x}/{peer}/{run}")
}

fn traffic_route(
    dir: &Directory,
    plan: &Spec,
    route: &OsStr,
    peer: &OsStr,
    run: &OsStr,
) -> io::Result<(Value, String)> {
    let route = route.to_str().ok_or_else(invalid)?;
    let peer = peer.to_str().ok_or_else(invalid)?;
    let run = run.to_str().ok_or_else(invalid)?;
    check(
        plan.route_sha256.as_deref() == Some(route)
            && run.len() == 16
            && run.bytes().all(|b| b.is_ascii_hexdigit()),
    )?;
    let payload = required(dir, "route.json")?;
    check(lab::digest(&payload) == route)?;
    let options: Value = serde_json::from_slice(&payload)?;
    check(match plan.packet.mode.as_str() {
        "score-three" => matches!(peer, "mac" | "rog"),
        "score-four" | "score-drop" => matches!(peer, "mac" | "rog" | "s21"),
        "score-phone" => peer == "s21",
        SHORT => {
            PEERS.contains(&peer)
                && options["short_reads"][peer]
                    .as_array()
                    .is_some_and(|ids| !ids.is_empty())
        }
        _ => false,
    })?;
    let peer_pin = options[peer]["pin"]
        .as_str()
        .ok_or_else(invalid)?
        .to_owned();
    check(pin(&peer_pin))?;
    if let Some(limit) = options.get("traffic_limit_bytes") {
        check(limit.as_u64().is_some_and(|value| value > 0))?;
    }
    Ok((options, peer_pin))
}

fn finish_traffic(
    path: &Path,
    dir: &Directory,
    plan: &Spec,
    config: &str,
    scope: &str,
    args: &[OsString],
) -> io::Result<()> {
    let [route, peer, run, body] = args else {
        return Err(invalid());
    };
    let (_, expected_peer) = traffic_route(dir, plan, route, peer, run)?;
    let peer = peer.to_str().ok_or_else(invalid)?;
    let session = lab::check(path, config, scope, true)?;
    let run = run.to_str().ok_or_else(invalid)?;
    let issued: Vec<WireRequest> = serde_json::from_slice(&required(dir, "wire-request-v2.json")?)?;
    check(
        issued
            .iter()
            .any(|request| request.peer == peer && request.run == run),
    )?;
    let key = traffic_key(session.generation, peer, run);
    let root = lab::traffic_root(path)?;
    let body = body.to_str().ok_or_else(invalid)?;
    if body == "-" {
        return crate::ownership::lab_traffic::finish_uncertain(&root, &key);
    }
    let raw = kvalah_memory_lab::verify_wire_receipt(&required(dir, "leaf.der")?, body.as_bytes())?;
    check(
        raw.run == run
            && raw.consent == session.generation.to_string()
            && raw.peer == expected_peer
            && raw.protocol == plan.packet.protocol,
    )?;
    let bytes = raw.rx.checked_add(raw.tx).ok_or_else(invalid)?;
    crate::ownership::lab_traffic::finish(&root, &key, bytes)
}

fn request_stop(
    path: &Path,
    profile: &Directory,
    config: &str,
    scope: &str,
    expected: Option<u64>,
    ui_probe: bool,
) -> io::Result<Value> {
    let ingress_ms = kvalah_platform::kernel_uptime_ms();
    let ingress_qpc = kvalah_platform::appcontainer::monotonic_ns().ok();
    let previous = lab::check(path, config, scope, true)?;
    let _lock = transition_lock(profile)?;
    let session = lab::check(path, config, scope, true)?;
    check(previous.generation == session.generation)?;
    if expected.is_some_and(|expected| expected != session.generation) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Stop generation differs from current consent",
        ));
    }
    let generation = session.generation.to_string();
    let consumed = marker_matches(profile, "consumed", &generation)?;
    let terminal = marker_matches(profile, "terminal", &generation)?;
    let prepared = marker_matches(profile, "short-network-consumed", &generation)?;
    check(!terminal || consumed)?;
    if ui_probe && (!consumed || terminal) {
        return Err(io::Error::other(
            "UI Stop has no still-running protected scorer",
        ));
    }
    let duplicate = match profile.read("revoked", 64).map_err(io::Error::other)? {
        Some(bytes) => {
            check(bytes == b"mt01")?;
            true
        }
        None => {
            profile
                .create("revoked", b"mt01")
                .map_err(io::Error::other)?;
            false
        }
    };
    let observed = if terminal {
        "terminal"
    } else if consumed {
        "dispatched"
    } else if prepared {
        "page-preparation"
    } else {
        "before-dispatch"
    };
    let acknowledgement =
        stop_observation(profile, &session, config, ingress_ms, observed, duplicate)
            .unwrap_or_else(|error| {
                eprintln!("Stop acknowledgement capture failed: {error}");
                None
            });
    let clock = acknowledgement.as_deref().and_then(|ack| {
        stop_clock(profile, &session, config, ack, ingress_qpc, duplicate).unwrap_or_else(|error| {
            eprintln!("Stop acknowledgement clock capture failed: {error}");
            None
        })
    });
    let mut response = json!({
        "generation": generation,
        "observed": observed,
        "already_requested": duplicate,
        "acknowledgement_sha256": acknowledgement,
    });
    if ui_probe && (duplicate || clock.is_none()) {
        return Err(io::Error::other(
            "UI Stop did not produce the original timed ACK",
        ));
    }
    if let Some((clock, digest)) = clock {
        response["native_ingress_qpc_ns"] = json!(clock.ingress_qpc_ns);
        response["ack_persisted_qpc_ns"] = json!(clock.persisted_qpc_ns);
        response["ack_clock_sha256"] = json!(digest);
    }
    Ok(response)
}

fn stop_observation(
    dir: &Directory,
    session: &lab::Session,
    config: &str,
    ingress_ms: u64,
    phase: &str,
    duplicate: bool,
) -> io::Result<Option<String>> {
    let generation = session.generation.to_string();
    let name = format!("mt01-stop-ack-{generation}.json");
    let raw = if duplicate {
        let Some(raw) = dir.read(&name, 8192).map_err(io::Error::other)? else {
            // The revoke flag can outlive a crash during the first ACK write.
            // A later caller has no record of the original Stop time.
            return Ok(None);
        };
        let receipt: Value = serde_json::from_slice(&raw)?;
        check(
            receipt["generation"] == generation
                && receipt["config"] == config
                && receipt["consent"] == session.receipt,
        )?;
        raw
    } else {
        let raw = serde_json::to_vec(&json!({
            "schema": 1,
            "generation": generation,
            "config": config,
            "consent": session.receipt,
            "clock": "windows-kernel-uptime-ms",
            "ingress_ms": ingress_ms,
            "ack_ms": kvalah_platform::kernel_uptime_ms(),
            "phase_observed": phase,
            "revocation_persisted": true,
        }))?;
        dir.create(&name, &raw).map_err(io::Error::other)?;
        raw
    };
    Ok(Some(lab::digest(&raw)))
}

fn stop_clock(
    profile: &Directory,
    session: &lab::Session,
    config: &str,
    ack: &str,
    ingress_qpc: Option<u64>,
    duplicate: bool,
) -> io::Result<Option<(kvalah_memory_lab::stop_evidence::AckClock, String)>> {
    use kvalah_memory_lab::stop_evidence::{ACK_CLOCK, AckClock};
    let generation = session.generation.to_string();
    let member = format!("mt01-stop-clock-{generation}.json");
    let (record, raw) = if duplicate {
        let Some(raw) = profile.read(&member, 8192).map_err(io::Error::other)? else {
            return Ok(None);
        };
        let record: AckClock = serde_json::from_slice(&raw)?;
        record.check(&generation, config, &session.receipt, ack)?;
        (record, raw)
    } else {
        let Some(ingress) = ingress_qpc else {
            return Ok(None);
        };
        let record = AckClock {
            schema: 1,
            clock: ACK_CLOCK.into(),
            generation: generation.clone(),
            config: config.into(),
            consent: session.receipt.clone(),
            ack_sha256: ack.into(),
            ingress_qpc_ns: ingress.to_string(),
            persisted_qpc_ns: kvalah_platform::appcontainer::monotonic_ns()?.to_string(),
        };
        record.check(&generation, config, &session.receipt, ack)?;
        let raw = serde_json::to_vec(&record)?;
        profile.create(&member, &raw).map_err(io::Error::other)?;
        (record, raw)
    };
    Ok(Some((record, lab::digest(&raw))))
}

#[cfg(test)]
#[test]
fn stop_ack_replay_preserves_first_time_and_cannot_reconstruct_a_lost_record() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let dir = Directory::open(scratch.path()).map_err(io::Error::other)?;
    let session = lab::Session {
        generation: 14,
        issued: 0,
        expires: 10,
        active: None,
        binding: "fixture".into(),
        identity: "fixture".into(),
        receipt: "test-only-receipt".into(),
        anchored: true,
    };
    assert!(stop_observation(&dir, &session, "fixture", 1, "before-dispatch", true)?.is_none());
    let original = stop_observation(&dir, &session, "fixture", 2, "before-dispatch", false)?;
    assert!(original.is_some());
    assert_eq!(
        original,
        stop_observation(&dir, &session, "fixture", 99, "terminal", true)?
    );
    assert!(stop_observation(&dir, &session, "different", 99, "terminal", true).is_err());

    let ack = original.ok_or_else(invalid)?;
    let at = kvalah_platform::appcontainer::monotonic_ns()?;
    assert!(stop_clock(&dir, &session, "fixture", &ack, Some(at), true)?.is_none());
    let (clock, digest) =
        stop_clock(&dir, &session, "fixture", &ack, Some(at), false)?.ok_or_else(invalid)?;
    assert_eq!(clock.ingress_qpc_ns, at.to_string());
    let (_, replayed) =
        stop_clock(&dir, &session, "fixture", &ack, None, true)?.ok_or_else(invalid)?;
    assert_eq!(replayed, digest);
    assert!(stop_clock(&dir, &session, "fixture", "other-ack", None, true).is_err());
    Ok(())
}

fn transition_lock(dir: &Directory) -> io::Result<fs::File> {
    let lock = dir
        .lock_file(".memory-transition-lock")
        .map_err(io::Error::other)?;
    lock.lock()?;
    Ok(lock)
}

fn claim_phone_transition(
    path: &Path,
    profile: &Directory,
    config: &str,
    scope: &str,
    accepted: &lab::Session,
) -> io::Result<fs::File> {
    let lock = transition_lock(profile)?;
    let current = lab::check(path, config, scope, false)?;
    check(current.generation == accepted.generation && current.receipt == accepted.receipt)?;
    let generation = current.generation.to_string();
    for marker in [
        "short-network-consumed",
        "consumed",
        "mt013-phone-start-issued",
    ] {
        check(!marker_matches(profile, marker, &generation)?)?;
    }
    Ok(lock)
}

fn keep_phone_record(dir: &Directory, name: &str, raw: &[u8]) -> io::Result<()> {
    match dir.read(name, 8192).map_err(io::Error::other)? {
        Some(prior) => check(raw == prior),
        None => dir.create(name, raw).map_err(io::Error::other),
    }
}

fn keep_phone_readiness(dir: &Directory, name: &str, raw: &[u8], publish: bool) -> io::Result<()> {
    let keep = |bytes: &[u8]| {
        keep_phone_record(
            dir,
            &format!("s21-readiness-{}.json", lab::digest(bytes)),
            bytes,
        )
    };
    keep(raw)?;
    if !publish {
        return Ok(());
    }
    match dir.read(name, 8192).map_err(io::Error::other)? {
        Some(prior) if prior == raw => Ok(()),
        Some(prior) => {
            keep(&prior)?;
            dir.replace_checked(name, &prior, raw)
                .map_err(io::Error::other)
        }
        None => dir.create(name, raw).map_err(io::Error::other),
    }
}

#[cfg(test)]
#[test]
fn phone_readiness_refresh_preserves_originals_and_only_updates_a_live_pointer() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let dir = Directory::open(scratch.path()).map_err(io::Error::other)?;
    let name = "readiness-s21.json";
    let first = br#"{ "payload": "first" }"#;
    let newer = br#"{"payload":"newer"}"#;
    let read = |name: &str| dir.read(name, 8192).map_err(io::Error::other);
    keep_phone_readiness(&dir, name, first, true)?;
    keep_phone_readiness(&dir, name, newer, false)?;
    assert_eq!(read(name)?.as_deref(), Some(first.as_slice()));
    keep_phone_readiness(&dir, name, newer, true)?;
    keep_phone_readiness(&dir, name, newer, true)?;
    assert_eq!(read(name)?.as_deref(), Some(newer.as_slice()));
    for original in [first.as_slice(), newer.as_slice()] {
        let member = format!("s21-readiness-{}.json", lab::digest(original));
        assert_eq!(read(&member)?.as_deref(), Some(original));
    }
    Ok(())
}

fn marker_matches(dir: &Directory, name: &str, generation: &str) -> io::Result<bool> {
    let marker = dir.read(name, 64).map_err(io::Error::other)?;
    if let Some(marker) = marker {
        check(marker == generation.as_bytes())?;
        return Ok(true);
    }
    Ok(false)
}

fn runtime_pin(root: &Path, poll: &impl Fn() -> io::Result<()>) -> io::Result<String> {
    let mut files = std::collections::BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for e in fs::read_dir(dir)? {
            let p = e?.path();
            let ty = p.symlink_metadata()?.file_type();
            use std::os::windows::fs::MetadataExt;
            check(!ty.is_symlink() && p.symlink_metadata()?.file_attributes() & 0x400 == 0)?;
            if ty.is_dir() {
                pending.push(p);
            } else {
                check(ty.is_file())?;
                let key = p
                    .strip_prefix(root)
                    .map_err(|_| invalid())?
                    .to_str()
                    .ok_or_else(invalid)?
                    .replace('\\', "/");
                files.insert(key, p);
            }
            check(files.len() + pending.len() < 6000)?;
        }
    }
    check(files.len() == 4644)?;
    let mut h = Sha256::new();
    let mut buf = vec![0; 1 << 20];
    for (i, (k, p)) in files.into_iter().enumerate() {
        if i % 128 == 0 {
            poll()?;
        }
        h.update(k.as_bytes());
        h.update([0]);
        let mut f = File::open(p)?;
        let mut part = Sha256::new();
        let mut total = 0;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            part.update(&buf[..n]);
            total += n;
            if total > 32 << 20 {
                poll()?;
                total = 0;
            }
        }
        h.update(part.finalize());
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_ui_packet_cannot_run_under_a_legacy_scoring_command() -> io::Result<()> {
        use kvalah_memory_lab::{short_pages::FROZEN_ROWS, ui_qualification::SUBSET};
        let mut packet = Packet {
            mode: UI.into(),
            n: 32,
            protocol: PROTOCOL.into(),
            root: std::env::current_dir()?,
            files: BTreeMap::from([
                ("rows.json".into(), SUBSET.into()),
                ("model.safetensors".into(), RECIPIENT.into()),
                ("bank.json".into(), BANK.into()),
                (
                    "memory.safetensors".into(),
                    "37b02b12bbc0e5ea1d800ba11b4401410157fa962019114c8dfc7458ffec0c2b".into(),
                ),
            ]),
        };
        packet.validate()?;
        assert_eq!(
            require_isolated_launcher(&packet).unwrap_err().to_string(),
            LAUNCHER_DENIAL,
        );
        packet.n = 3;
        assert!(packet.validate().is_err());
        packet.n = 128;
        assert!(packet.validate().is_err());
        packet.n = 32;
        packet.files.insert("rows.json".into(), FROZEN_ROWS.into());
        assert!(packet.validate().is_err());
        Ok(())
    }

    #[test]
    fn only_memory_reserve_denial_is_observed_without_admission() -> io::Result<()> {
        assert_eq!(duty_memory_sample(Ok(true))?, Some(true));
        assert_eq!(duty_memory_sample(Ok(false))?, Some(false));
        assert_eq!(
            duty_memory_sample(Err(io::Error::other(MemoryReserve)))?,
            None
        );
        let stopped = io::Error::new(io::ErrorKind::PermissionDenied, "session cancelled");
        assert_eq!(
            duty_memory_sample(Err(stopped)).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(duty_memory_sample(Err(io::Error::other("memory reserve"))).is_err());
        Ok(())
    }

    #[test]
    fn no_scoring_rows_in_extraction() {
        let mut p = Packet {
            mode: "extract".into(),
            n: 256,
            protocol: PROTOCOL.into(),
            root: std::env::current_dir().unwrap(),
            files: BTreeMap::from([
                ("model.safetensors".into(), DONOR.into()),
                (
                    "rows.json".into(),
                    "20b2221a4e2775f8c83e0944423f44f9bd22e0262b6995fcf38dfee2ac58d5f3".into(),
                ),
            ]),
        };
        p.validate().unwrap();
        p.files.insert(
            "rows.json".into(),
            "4a3faf5cc73cd4f9c466dcbcb7b8e66e21f35b218f2d8a4c21fa4506e011c52c".into(),
        );
        assert!(p.validate().is_err());
        p.n = 128;
        assert!(p.validate().is_err());
        p.mode = "score-donor".into();
        p.validate().unwrap();
        p.files.insert("labels.json".into(), DONOR.into());
        assert!(p.validate().is_err());
        p.mode = "score-four".into();
        assert!(p.validate().is_err());
        p.files = BTreeMap::from([
            (
                "rows.json".into(),
                "bbeefd6e3b5ea8522633db74af125df21a22221143e085db98a2de324beef1f1".into(),
            ),
            ("model.safetensors".into(), RECIPIENT.into()),
            (
                "bank.json".into(),
                "9f91b1da22d6cd07696a3bc454ef4743221af37b0e89fee609a0bceb58aa7681".into(),
            ),
            (
                "memory.safetensors".into(),
                "37b02b12bbc0e5ea1d800ba11b4401410157fa962019114c8dfc7458ffec0c2b".into(),
            ),
        ]);
        p.validate().unwrap();
        p.files.insert("table.safetensors".into(), RECIPIENT.into());
        assert!(p.validate().is_err());
        p.files.remove("table.safetensors");
        p.files.insert("bank.json".into(), DONOR.into());
        assert!(p.validate().is_err());
    }
}
