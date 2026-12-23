//! Protected MT01.2 preparation. The scorer never opens a storage socket.
use super::{fragment, memory::Spec, *};
pub(super) mod capture;
pub(super) mod full_gate;
mod phone;
mod receipt;
use crate::ownership::{
    Lease,
    lab::{self, LabRole},
    lab_traffic,
};
use kvalah_memory_lab::{
    BrokerRequest, CAMPAIGN_PROOF_LIMIT, PeerProof, ReadGrant, SHORT_PROOF_LIMIT, campaign,
    planned_wire_window, short_campaign,
    short_pages::{self, Role, Selection},
    verify_page_proof,
};
use kvalah_platform::OwnedProcess;
use kvalah_transport::duplex::WireQuota;
pub(super) use receipt::{Prior, binding, publish, replay, write_scored};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, Read, Write},
    os::windows::fs::MetadataExt,
    process::{Command, Stdio},
    sync::Arc,
    thread,
};

const SIZE: u64 = 3072;
const MAX_PROOF: u64 = SHORT_PROOF_LIMIT;
const LAUNCH: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../scripts/lab/memory-transfer/launch_fragment.py"
));

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    desktop: String,
    broker: Broker,
    peers: BTreeMap<Role, fragment::Plan>,
    seed_policy: String,
    verified_cache_rows: u32,
    #[serde(default)]
    full_run_evidence_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Broker {
    package: String,
    helper: String,
    pin: String,
    python: PathBuf,
    denied: [String; 4],
}

impl Broker {
    fn certificate(&self, home: &Path) -> io::Result<Vec<u8>> {
        fragment::verify_script_launcher(&self.python)?;
        let certificate = read_regular(&home.join("identity.der"), 1024)?;
        ensure(
            fragment::digest_file(&home.join("kvalah-memory-lab.exe"))? == self.helper
                && lab::digest(&certificate) == self.pin
                && self
                    .denied
                    .iter()
                    .all(|name| Path::new(name).is_absolute() && Path::new(name).is_file()),
            "broker identity, helper or its existing denial controls changed",
        )?;
        Ok(certificate)
    }
}

fn ensure(ok: bool, detail: &'static str) -> io::Result<()> {
    ok.then_some(()).ok_or_else(|| io::Error::other(detail))
}

fn read_regular(path: &Path, maximum: u64) -> io::Result<Vec<u8>> {
    let metadata = path.symlink_metadata()?;
    ensure(
        metadata.is_file() && metadata.file_attributes() & 0x400 == 0 && metadata.len() <= maximum,
        "short page file outside the authorized regular-file contract",
    )?;
    let mut value = Vec::new();
    fs::File::open(path)?
        .take(maximum + 1)
        .read_to_end(&mut value)?;
    ensure(
        value.len() as u64 == metadata.len(),
        "short page input changed while reading",
    )?;
    Ok(value)
}

fn exclusive(path: &Path, value: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?;
    file.write_all(value)?;
    file.sync_all()
}

struct Sandbox {
    home: PathBuf,
    leaf: Vec<u8>,
}

impl Sandbox {
    fn inspect(plan: &fragment::Plan, desktop: &str) -> io::Result<Self> {
        plan.validate()?;
        let home = plan.home()?;
        let leaf = read_regular(&home.join("identity.der"), 1024)?;
        ensure(
            plan.desktop == desktop,
            "short runtime bound to a different Desktop image",
        )?;
        plan.verify_images(&home, &leaf)?;
        ensure(
            plan.denied.iter().all(|p| Path::new(p).is_file()),
            "all four denial controls must be present outside the sandbox",
        )?;
        Ok(Self { home, leaf })
    }
}

pub(super) struct Admission {
    route: Route,
    plan: short_pages::Plan,
    receivers: BTreeMap<Role, Sandbox>,
    broker: PathBuf,
    broker_certificate: Vec<u8>,
    rows: Vec<u8>,
    bank: Vec<u8>,
    route_pin: String,
    locals: PathBuf,
    campaign_cache: Option<campaign::Cache>,
    catalog: Option<Vec<u8>>,
}

pub(super) fn route_bytes(dir: &Directory, selection: Selection) -> io::Result<Vec<u8>> {
    if selection.is_campaign() {
        dir.read("route.json", 128 * 1024)
            .map_err(io::Error::other)?
            .ok_or_else(invalid)
    } else {
        required(dir, "route.json")
    }
}

pub(super) fn prepare(path: &Path, dir: &Directory, recipe: &Spec) -> io::Result<Admission> {
    let selection = Selection::parse(&recipe.packet.mode, recipe.packet.n)?;
    let route_raw = route_bytes(dir, selection)?;
    let route_pin = lab::digest(&route_raw);
    ensure(
        recipe.route_sha256.as_deref() == Some(&route_pin),
        "short route differs from the grant",
    )?;
    let route: Route = serde_json::from_slice(&route_raw)?;
    ensure(
        route.seed_policy == "already_placed",
        "protected seed policy",
    )?;
    let cache = selection
        .cache(route.verified_cache_rows)
        .map_err(|_| io::Error::other("short cache policy"))?;
    let catalog = if selection.is_campaign() {
        ensure(
            route
                .full_run_evidence_sha256
                .as_deref()
                .is_some_and(|pin| kvalah_transport::parse_certificate_pin(pin).is_ok()),
            "campaign evidence index pin is missing",
        )?;
        let catalog = dir
            .read(campaign::CATALOG_FILE, 64 * 1024)
            .map_err(io::Error::other)?
            .ok_or_else(invalid)?;
        Some(catalog)
    } else {
        ensure(
            route.full_run_evidence_sha256.is_none(),
            "short cache policy",
        )?;
        None
    };
    let desktop = fragment::digest_file(&std::env::current_exe()?)?;
    ensure(route.desktop == desktop, "short route Desktop SHA changed")?;
    let rows = read_regular(
        &recipe.packet.root.join("rows.json"),
        selection.input_limit(),
    )?;
    let bank = read_regular(&recipe.packet.root.join("bank.json"), 512 * 1024)?;
    let frozen = read_regular(
        recipe.short_source.as_ref().ok_or_else(invalid)?,
        8 * 1024 * 1024,
    )?;
    let plan = selection.authorize(&frozen, &rows, &bank, catalog.as_deref())?;
    let assigned: Vec<_> = [Role::Rog, Role::Mac, Role::S21]
        .into_iter()
        .filter(|&role| !plan.reads(role).is_empty())
        .collect();
    ensure(
        route.peers.keys().copied().eq(assigned),
        "short peer roster changed",
    )?;
    let scorer = fragment::package_home(&recipe.package)?;
    ensure(
        recipe.packet.root.canonicalize()? == scorer.join("input")
            && recipe.runtime.canonicalize()? == scorer.join("rx"),
        "compute packet outside its isolated runtime workspace",
    )?;
    let broker = fragment::package_home(&route.broker.package)?;
    let broker_certificate = route.broker.certificate(&broker)?;
    ensure(
        broker != scorer,
        "broker and scorer must use distinct AppContainer workspaces",
    )?;
    let mut packages = BTreeSet::from([route.broker.package.to_ascii_lowercase()]);
    let mut pinning = BTreeSet::new();
    let mut targets = BTreeSet::new();
    let mut receivers = BTreeMap::new();
    for (&role, config) in &route.peers {
        let fixed_endpoint = match role {
            Role::Rog => {
                config.endpoint.port() == 47542
                    && route
                        .peers
                        .get(&Role::Mac)
                        .is_some_and(|mac| mac.endpoint.ip() == config.endpoint.ip())
            }
            Role::Mac | Role::S21 => config.endpoint.port() == 45891,
            Role::Msi => false,
        };
        let scheduled = match (selection, cache, &config.fragment) {
            (Selection::ScoreFour, Some(cache), ReadGrant::Campaign(grant))
                if grant.cache == cache && grant.role == role =>
            {
                grant.reads == campaign::schedule(&plan, role, cache)?.fetch
            }
            (Selection::ScoreShortCacheV1, Some(cache), ReadGrant::Qualification(grant))
                if grant.role == role =>
            {
                grant.reads == campaign::schedule(&plan, role, cache)?.fetch
            }
            (_, None, ReadGrant::Short(grant)) => grant.reads == plan.reads(role),
            _ => false,
        };
        ensure(
            fixed_endpoint
                && scheduled
                && config.uuid == recipe.uuid
                && packages.insert(config.package.to_ascii_lowercase())
                && pinning.insert(&config.peer)
                && targets.insert(config.endpoint),
            "short read list, peer identity, package or placement changed",
        )?;
        let sandbox = Sandbox::inspect(config, &desktop)?;
        receivers.insert(role, sandbox);
    }
    let locals = path.join("local-fragments");
    ensure(
        locals.symlink_metadata()?.file_attributes() & 0x400 == 0,
        "local fragment store is a reparse point",
    )?;
    let found = fs::read_dir(&locals)?
        .map(|item| item?.file_name().into_string().map_err(|_| invalid()))
        .collect::<io::Result<BTreeSet<_>>>()?;
    let local = plan.reads(Role::Msi).into_iter().collect::<BTreeSet<_>>();
    ensure(
        found == local,
        "local scope must contain exactly the authorized objects",
    )?;
    for id in local {
        let body = read_regular(&locals.join(&id), SIZE)?;
        ensure(
            body.len() as u64 == SIZE && lab::digest(&body) == id,
            "local fragment identity",
        )?;
    }
    Ok(Admission {
        route,
        plan,
        receivers,
        broker,
        broker_certificate,
        rows,
        bank,
        route_pin,
        locals,
        campaign_cache: cache,
        catalog,
    })
}

impl Admission {
    pub(super) fn campaign_proof(&self) -> io::Result<Value> {
        ensure(
            self.plan.selection.is_campaign(),
            "not the frozen protected campaign",
        )?;
        Ok(json!({
            "helper": self.route.broker.helper,
            "planned_wire_bytes": self.peer_reservations()?,
            "read_grants": self.read_grant_subjects()?,
        }))
    }

    fn read_grant_subjects(&self) -> io::Result<BTreeMap<Role, String>> {
        self.route
            .peers
            .iter()
            .map(|(&role, peer)| Ok((role, peer.fragment.subject()?)))
            .collect()
    }

    fn peer_reservations(&self) -> io::Result<BTreeMap<Role, u64>> {
        self.route
            .peers
            .iter()
            .map(|(&role, peer)| {
                let count =
                    u32::try_from(peer.fragment.reads().len() + 1).map_err(|_| invalid())?;
                Ok((role, planned_wire_window(count)?))
            })
            .collect()
    }

    fn proof_limit(&self) -> u64 {
        if self.plan.selection.is_campaign() {
            CAMPAIGN_PROOF_LIMIT
        } else {
            MAX_PROOF
        }
    }

    pub(super) fn predecessor(&self, authority: &Directory, recipe: &Spec) -> io::Result<()> {
        if let Some(prior) = &recipe.short_prior {
            receipt::require_prior(authority, prior, &self.route, &recipe.packet, None)?;
        }
        Ok(())
    }

    pub(super) fn authorize(
        &self,
        authority: &Directory,
        recipe: &Spec,
        session: &lab::Session,
    ) -> io::Result<()> {
        if let Some(prior) = &recipe.short_prior {
            receipt::require_prior(authority, prior, &self.route, &recipe.packet, Some(session))?;
        }
        if let Some(phone) = self.route.peers.get(&Role::S21) {
            phone::observe(
                authority,
                phone,
                &self.route_pin,
                &recipe.packet.protocol,
                session,
            )?;
        }
        Ok(())
    }

    fn check_pages(
        &self,
        proof: &Value,
        generation: &str,
        directory: &Path,
    ) -> io::Result<Vec<Vec<u8>>> {
        let pages = proof["pages"].as_array().ok_or_else(invalid)?;
        ensure(
            proof["broker"] == true
                && proof["generation"] == generation
                && proof["route"] == self.route_pin
                && proof["selection"] == serde_json::to_value(self.plan.selection)?
                && pages.len() == self.plan.pages.len(),
            "short page proof differs from the current grant or plan",
        )?;
        let mut bodies = Vec::new();
        for (i, (page, expected)) in pages.iter().zip(&self.plan.pages).enumerate() {
            let body = read_regular(&directory.join(format!("page-{i}")), 192 * SIZE)?;
            let positions = page["positions"].as_array().ok_or_else(invalid)?;
            ensure(
                page["i"] == i
                    && page["source_index"] == expected.source_index
                    && page["row"] == expected.row
                    && page["row_digest"] == expected.digest
                    && page["bytes"] == body.len()
                    && positions.len() == expected.positions.len(),
                "short broker page receipt mismatch",
            )?;
            for (position, (actual, entry)) in positions.iter().zip(&expected.positions).enumerate()
            {
                ensure(
                    actual["position"] == position
                        && actual["role"] == entry.role.name()
                        && actual["object"] == entry.object
                        && actual["read"]["object"] == entry.object,
                    "short broker position receipt mismatch",
                )?;
            }
            bodies.push(body);
        }
        self.plan.page_proof(bodies.iter().cloned())?;
        if self.plan.selection == Selection::ScoreShortCacheV1 {
            self.check_cache_qualification(pages, generation)?;
        }
        Ok(bodies)
    }

    fn check_cache_qualification(&self, pages: &[Value], generation: &str) -> io::Result<()> {
        let mut sessions = BTreeSet::new();
        for (&role, peer) in &self.route.peers {
            let schedule = campaign::schedule(&self.plan, role, campaign::Cache::Verified)?;
            let mut binding = None;
            for ((signed, expected), uses) in pages.iter().zip(&self.plan.pages).zip(schedule.uses)
            {
                let first_uses: BTreeMap<_, _> =
                    expected.ordered_reads(role).into_iter().zip(uses).collect();
                for position in signed["positions"]
                    .as_array()
                    .ok_or_else(invalid)?
                    .iter()
                    .filter(|position| position["role"] == role.name())
                {
                    let object = position["object"].as_str().ok_or_else(invalid)?;
                    let planned = first_uses.get(object).ok_or_else(invalid)?;
                    let read = &position["read"];
                    let session = read["binding"].as_str().ok_or_else(invalid)?;
                    kvalah_transport::parse_certificate_pin(session).map_err(|_| invalid())?;
                    ensure(
                        read["generation"] == generation
                            && read["run"] == peer.fragment.run()
                            && read["sequence"] == planned.sequence
                            && read["cache_hit"] == planned.cache_hit
                            && binding.is_none_or(|known| known == session),
                        "cache hit does not cite its original read in this peer session",
                    )?;
                    binding = Some(session);
                }
            }
            ensure(
                sessions.insert(binding.ok_or_else(invalid)?),
                "cache qualification shared a peer session",
            )?;
        }
        Ok(())
    }

    pub(super) fn reuse(
        &self,
        dir: &Directory,
        recipe: &Spec,
        generation: &str,
    ) -> io::Result<Option<Value>> {
        let Some(sealed) = dir
            .read("short-pages-sealed.json", self.proof_limit())
            .map_err(io::Error::other)?
        else {
            return Ok(None);
        };
        let proof = verify_page_proof(&self.broker_certificate, &sealed)?;
        ensure(
            required(dir, "short-network-consumed")? == generation.as_bytes()
                && serde_json::from_slice::<Value>(
                    &dir.read("short-pages.json", self.proof_limit())
                        .map_err(io::Error::other)?
                        .ok_or_else(invalid)?,
                )? == proof,
            "short page handoff differs from the consumed grant or signed proof",
        )?;
        self.check_pages(&proof, generation, &recipe.packet.root)?;
        let actual_bind = read_regular(
            &recipe.packet.root.join("cuda-page-bind.json"),
            if self.plan.selection.is_campaign() {
                16 * 1024
            } else {
                8192
            },
        )?;
        ensure(
            actual_bind == short_campaign::cuda_bind_bytes(&proof)?,
            "short CUDA bind differs from the verified broker proof",
        )?;
        Ok(Some(proof))
    }

    pub(super) fn references(&self, authority: &Directory) -> io::Result<Vec<[f64; 4]>> {
        receipt::references(authority, &self.plan)
    }
}

pub(super) fn require_cuda_bind(root: &Path, mode: &str, rows: usize) -> io::Result<()> {
    let selection = Selection::parse(mode, rows)?;
    let bind = read_regular(
        &root.join("cuda-page-bind.json"),
        if selection.is_campaign() {
            16 * 1024
        } else {
            8192
        },
    )?;
    let mut pages = Vec::with_capacity(selection.indices().len());
    for ordinal in 0..selection.indices().len() {
        pages.push(read_regular(
            &root.join(format!("page-{ordinal}")),
            192 * SIZE,
        )?);
    }
    short_campaign::verify_cuda_bind(&bind, &pages)
}

struct TransferPlan {
    authority: Directory,
    requests: Vec<(Role, String, u64)>,
}

fn transfer_plan(
    path: &Path,
    plan: &Admission,
    guard: &mut impl FnMut(LabRole) -> io::Result<()>,
    budget: (u8, u64),
    generation: &str,
) -> io::Result<TransferPlan> {
    let (cpu, available) = budget;
    ensure((1..=25).contains(&cpu), "short process CPU limit")?;
    ensure(
        !path.join("short-network-consumed").try_exists()?,
        "short transfer permission already consumed",
    )?;
    for (&role, sandbox) in &plan.receivers {
        ensure(
            !sandbox
                .home
                .join(format!(
                    "received-{}",
                    plan.route.peers[&role].fragment.run()
                ))
                .try_exists()?
                && !sandbox.home.join("fragment-receiver.json").try_exists()?,
            "short network store is not fresh",
        )?;
    }
    let authority = lab::traffic_root(path)?;
    let requests: Vec<_> = plan
        .peer_reservations()?
        .into_iter()
        .map(|(role, window)| (role, format!("short/{generation}/{}", role.name()), window))
        .collect();
    let total = requests.iter().try_fold(0_u64, |sum, (_, _, amount)| {
        sum.checked_add(*amount).ok_or_else(invalid)
    })?;
    guard(LabRole::Preflight)?;
    guard(LabRole::Read)?;
    lab_traffic::check_available(
        &authority,
        &format!("short-preflight/{generation}"),
        available,
        total,
    )?;
    Ok(TransferPlan {
        authority,
        requests,
    })
}

pub(super) fn preflight(
    path: &Path,
    plan: &Admission,
    guard: &mut impl FnMut(LabRole) -> io::Result<()>,
    budget: (u8, u64),
    generation: &str,
) -> io::Result<()> {
    let prepared = transfer_plan(path, plan, guard, budget, generation)?;
    let reservations = prepared
        .requests
        .into_iter()
        .map(|(role, _, amount)| (role, amount))
        .collect::<BTreeMap<_, _>>();
    println!(
        "{}",
        json!({"short_transfer_ready":true,"generation":generation,"parallel_reservations":reservations})
    );
    Ok(())
}

pub(super) struct TransferAttempt<'a> {
    pub session: &'a lab::Session,
    pub deadline: Instant,
    pub probe: bool,
    pub capture: bool,
}

pub(super) fn execute(
    path: &Path,
    dir: &Directory,
    plan: &Admission,
    recipe: &Spec,
    guard: &mut impl FnMut(LabRole) -> io::Result<()>,
    budget: (u8, u64),
    attempt: TransferAttempt<'_>,
) -> io::Result<()> {
    let TransferAttempt {
        session,
        deadline,
        probe,
        capture,
    } = attempt;
    let generation = &session.generation.to_string();
    let (cpu, available) = budget;
    let TransferPlan {
        authority,
        requests,
    } = transfer_plan(path, plan, guard, budget, generation)?;
    let reservations: Vec<_> = requests
        .iter()
        .map(|(_, key, amount)| (key.as_str(), *amount))
        .collect();
    let capture = if capture {
        let archive = dir
            .child(&capture::directory_name(generation), false)
            .map_err(io::Error::other)?;
        archive
            .create_directory("transfer-primary")
            .map_err(io::Error::other)?;
        Some(
            archive
                .child("transfer-primary", false)
                .map_err(io::Error::other)?,
        )
    } else {
        None
    };
    let mut lease = Lease::take(path, Workload::ModelTransfer)?;
    let setup = (|| {
        lease.require_transfer_drain()?;
        if let Some(prior) = recipe.short_prior.as_ref().filter(|_| !probe) {
            receipt::consume_prior(&authority, prior, session)?;
        }
        dir.create("short-network-consumed", generation.as_bytes())
            .map_err(io::Error::other)?;
        lease.start_meter()?;
        lab_traffic::reserve_exact(&authority, available, &reservations)
    })();
    if let Err(error) = setup {
        lease.quiesced()?;
        return Err(error);
    }

    let mut transcripts = BTreeMap::new();
    let mut failure = None;
    for (role, key, limit) in requests {
        if failure.is_some() {
            lab_traffic::finish(&authority, &key, 0)?;
            continue;
        }
        let sandbox = &plan.receivers[&role];
        let config = &plan.route.peers[&role];
        let wire = WireQuota::new(limit)?;
        let gate = &mut |purpose| {
            ensure(
                Instant::now() < deadline
                    && lab::digest(&route_bytes(dir, plan.plan.selection)?) == plan.route_pin,
                "short route revoked, expired or changed",
            )?;
            guard(purpose)
        };
        // An outer supervisor error deliberately retains the ownership fence and reservation.
        let verdict = fragment::supervise(
            config,
            &sandbox.home,
            &sandbox.leaf,
            (generation, cpu, deadline),
            Arc::clone(&wire),
            gate,
            if probe {
                fragment::Start::CheckOnly
            } else {
                fragment::Start::Page
            },
        )?;
        let (rx, tx) = wire.traffic();
        lab_traffic::finish(&authority, &key, rx.checked_add(tx).ok_or_else(invalid)?)?;
        eprintln!(
            "{}",
            json!({"short_transfer":role,"rx":rx,"tx":tx,"reserved":limit,
            "generation":generation,"run":config.fragment.run(),"settled":true,"tree_empty":true})
        );
        match verdict {
            Ok(log) if !probe => {
                transcripts.insert(role, log);
            }
            Err(error)
                if probe && error.kind() == io::ErrorKind::Interrupted && rx == 0 && tx == 0 => {}
            Err(error) => failure = Some(error),
            Ok(_) => failure = Some(invalid()),
        }
    }
    if let Some(error) = failure {
        lease.quiesced()?;
        return Err(error);
    }
    if probe {
        lease.quiesced()?;
        println!(
            "{}",
            json!({"short_receiver_stop":true,"generation":generation,"network_opened":false})
        );
        return Ok(());
    }

    let assembled = assemble(
        recipe,
        plan,
        transcripts,
        cpu,
        generation,
        guard,
        capture.as_ref(),
    );
    match assembled {
        // If the broker cannot prove its Job state, retain the fence.
        Err(error) => Err(error),
        Ok(result) => {
            let publication = result.and_then(|(proof, seal)| {
                guard(LabRole::Read)?;
                let bind = short_campaign::cuda_bind_bytes(&proof)?;
                exclusive(&recipe.packet.root.join("cuda-page-bind.json"), &bind)?;
                dir.create("short-pages.json", &serde_json::to_vec(&proof)?)
                    .map_err(io::Error::other)?;
                dir.create("short-pages-sealed.json", &seal)
                    .map_err(io::Error::other)?;
                Ok(())
            });
            lease.quiesced()?;
            publication
        }
    }
}

type PeerTranscripts = BTreeMap<Role, Vec<Value>>;
type SealedPage = (Value, Vec<u8>);

fn assemble(
    recipe: &Spec,
    run: &Admission,
    mut logs: PeerTranscripts,
    cpu: u8,
    generation: &str,
    guard: &mut impl FnMut(LabRole) -> io::Result<()>,
    capture: Option<&Directory>,
) -> io::Result<io::Result<SealedPage>> {
    let broker = &run.broker;
    let make_inputs = (|| {
        guard(LabRole::Read)?;
        let input = broker.join("inputs");
        fs::create_dir(&input)?;
        exclusive(&input.join("rows.json"), &run.rows)?;
        exclusive(&input.join("bank.json"), &run.bank)?;
        if let Some(raw) = &run.catalog {
            exclusive(&input.join(campaign::CATALOG_FILE), raw)?;
        }
        let handoff = broker.join("handoff");
        fs::create_dir(&handoff)?;
        let mut peers = BTreeMap::new();
        for role in Role::ALL {
            let ids: BTreeSet<_> = run.plan.reads(role).into_iter().collect();
            if ids.is_empty() {
                continue;
            }
            let destination = handoff.join(role.name());
            fs::create_dir(&destination)?;
            let body_capture = if let Some(capture) = capture {
                capture
                    .create_directory(role.name())
                    .map_err(io::Error::other)?;
                Some(
                    capture
                        .child(role.name(), false)
                        .map_err(io::Error::other)?,
                )
            } else {
                None
            };
            let source = if role == Role::Msi {
                run.locals.clone()
            } else {
                let config = &run.route.peers[&role];
                let recv = &run.receivers[&role];
                exclusive(&destination.join("receiver.der"), &recv.leaf)?;
                let transcript = logs.remove(&role).ok_or_else(invalid)?;
                if let Some(collect) = capture {
                    collect
                        .create(&format!("{}-receiver.der", role.name()), &recv.leaf)
                        .map_err(io::Error::other)?;
                    let wire = transcript
                        .iter()
                        .filter(|record| {
                            record.get("paired").is_some()
                                || matches!(record["op"].as_str(), Some("G" | "X"))
                        })
                        .try_fold(Vec::new(), |mut bytes, event| -> io::Result<_> {
                            serde_json::to_writer(&mut bytes, event)?;
                            bytes.push(b'\n');
                            Ok(bytes)
                        })?;
                    collect
                        .create(&format!("{}.ndjson", role.name()), &wire)
                        .map_err(io::Error::other)?;
                }
                peers.insert(
                    role,
                    PeerProof {
                        run: config.fragment.run().into(),
                        pin: config.peer.clone(),
                        generation: generation.into(),
                        receiver: lab::digest(&recv.leaf),
                        transcript,
                    },
                );
                recv.home
                    .join(format!("received-{}", config.fragment.run()))
            };
            for id in ids {
                guard(LabRole::Read)?;
                let bytes = read_regular(&source.join(&id), SIZE)?;
                ensure(lab::digest(&bytes) == id, "short handoff object changed")?;
                exclusive(&destination.join(&id), &bytes)?;
                if let Some(files) = &body_capture {
                    files.create(&id, &bytes).map_err(io::Error::other)?;
                }
            }
        }
        exclusive(
            &broker.join("short-broker.json"),
            &serde_json::to_vec(&BrokerRequest {
                selection: run.plan.selection,
                denied: run.route.broker.denied.clone(),
                generation: generation.into(),
                route: run.route_pin.clone(),
                peers,
                campaign_cache: run.campaign_cache,
            })?,
        )
    })();
    if let Err(error) = make_inputs {
        return Ok(Err(error));
    }
    ensure(
        run.route.broker.certificate(broker)? == run.broker_certificate,
        "broker certificate changed before launch",
    )?;
    let mut command = Command::new(&run.route.broker.python);
    command
        .args([
            "-I",
            "-B",
            "-S",
            "-c",
            LAUNCH,
            "assemble",
            &run.route.broker.package,
            &run.route.broker.helper,
            &cpu.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = OwnedProcess::spawn(command)?;
    let python_pid = child.id().ok_or_else(invalid)?;
    let (input, stdout, stderr) = child.take_pipes()?;
    drop(input);
    drop(stdout);
    let output = thread::spawn(move || {
        Box::new(BufReader::new(stderr).take(131_072))
            .lines()
            .collect::<io::Result<Vec<_>>>()
    });
    let result = loop {
        if let Err(error) = guard(LabRole::Read) {
            child.terminate()?;
            break Err(error);
        }
        if let Some(status) = child.try_wait()? {
            child.drain_after_exit(Duration::from_secs(5))?;
            break ensure(
                status.success(),
                "isolated short broker exited with failure",
            );
        }
        thread::sleep(Duration::from_millis(25));
    };
    let records = output
        .join()
        .map_err(|_| io::Error::other("short broker proof task panicked"))??;
    Ok((|| {
        let mut evidence = Vec::new();
        for line in records {
            eprintln!("{line}");
            if let Ok(event) = serde_json::from_str::<Value>(&line) {
                evidence.push(event);
            }
        }
        result?;
        let one = |key: &str| {
            let mut matching = evidence.iter().filter(|event| event[key] == true);
            let item = matching.next().ok_or_else(invalid)?;
            ensure(
                matching.next().is_none(),
                "duplicated short broker evidence",
            )?;
            Ok::<_, io::Error>(item)
        };
        let launch = one("appcontainer_launch")?;
        let terminal = one("appcontainer_terminal")?;
        let broker_evidence = one("broker")?;
        let directory = broker.join("pages-ready");
        let seal = read_regular(&directory.join("proof.json"), run.proof_limit())?;
        let proof = verify_page_proof(&run.broker_certificate, &seal)?;
        ensure(
            if run.plan.selection.is_campaign() {
                broker_evidence["pages"] == run.plan.pages.len()
                    && broker_evidence["generation"] == proof["generation"]
                    && broker_evidence["pid"] == proof["pid"]
                    && broker_evidence["route"] == proof["route"]
            } else {
                *broker_evidence == proof
            },
            "published page proof differs from the isolated broker output",
        )?;
        ensure(
            launch["parent"] == python_pid
                && launch["binary_sha256"] == run.route.broker.helper
                && launch["action"] == "assemble-short"
                && launch["capabilities"] == 0
                && launch["no_child_process_creation"] == true
                && launch["handles"] == 3
                && launch["job_member_count"] == 1
                && launch["pid"] == proof["pid"]
                && terminal["pid"] == proof["pid"]
                && terminal["exit"] == 0
                && terminal["job_active"] == 0
                && terminal["job_drained"] == true
                && proof["generation"] == generation
                && proof["denials"]
                    .as_array()
                    .is_some_and(|list| list.len() == 4 && list.iter().all(|e| e["code"] == 5)),
            "short broker isolation or lifecycle is unproved",
        )?;
        let first = run
            .plan
            .pages
            .first()
            .and_then(|page| page.positions.first())
            .ok_or_else(invalid)?;
        let pid =
            u32::try_from(proof["pid"].as_u64().ok_or_else(invalid)?).map_err(io::Error::other)?;
        let store_read: short_pages::StoreReadObservation =
            serde_json::from_value(proof["first_store_read"].clone())?;
        store_read.verify(pid, &first.object)?;
        let bodies = run.check_pages(&proof, generation, &directory)?;
        if let Some(capture) = capture {
            capture
                .create("page-seal.json", &seal)
                .map_err(io::Error::other)?;
            capture
                .create("broker.der", &run.broker_certificate)
                .map_err(io::Error::other)?;
            for (ordinal, bytes) in bodies.iter().enumerate() {
                guard(LabRole::Read)?;
                capture
                    .create(&format!("page-{ordinal}"), bytes)
                    .map_err(io::Error::other)?;
            }
        }
        eprintln!(
            "{}",
            json!({
                "event":"mt013-isolation-observation","role":"broker","generation":generation,
                "pid":pid,"parent_pid":python_pid,"image":run.route.broker.helper,
                "route":run.route_pin,"launch":launch,"terminal":terminal,
                "access_denials":proof["denials"],"store_read":store_read,
                "page_seal_sha256":lab::digest(&seal),"local_job_empty":true,
                "boot_ms":kvalah_platform::kernel_uptime_ms(),
            }),
        );
        // No scoring process has started. Publishing all validated pages is a prerequisite.
        for (i, bytes) in bodies.iter().enumerate() {
            guard(LabRole::Read)?;
            exclusive(&recipe.packet.root.join(format!("page-{i}")), bytes)?;
        }
        Ok((proof, seal))
    })())
}
