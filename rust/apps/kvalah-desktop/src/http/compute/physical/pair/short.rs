//! Protected MT01.2 preparation. The scorer never opens a storage socket.
use super::{fragment, memory::Spec, *};
pub(super) mod capture;
pub(super) mod cuda;
pub(super) mod full_gate;
mod phone;
mod receipt;
pub(super) mod ui_gate;
use crate::ownership::{
    Lease,
    lab::{self, LabRole},
    lab_traffic,
};
use kvalah_memory_lab::{
    BROKER_FAILURE_FILE, BrokerRequest, CAMPAIGN_PROOF_LIMIT, PeerProof, ReadGrant,
    SHORT_PROOF_LIMIT,
    broker_evidence::BROKER_MEMORY_LIMIT_BYTES,
    campaign, planned_wire_window, short_campaign,
    short_pages::{self, Role, Selection},
    ui_qualification, verify_page_proof,
};
use kvalah_platform::appcontainer;
use kvalah_protocol::hash::sha256_reader;
use kvalah_transport::duplex::WireQuota;
pub(super) use receipt::{Prior, binding, publish, replay, write_scored};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    sync::Arc,
    thread,
};

const SIZE: u64 = 3072;
const MAX_PROOF: u64 = SHORT_PROOF_LIMIT;
const BROKER_WINDOW: Duration = Duration::from_secs(72);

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
    #[serde(default)]
    ui_readiness: Option<ui_gate::Build>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Broker {
    package: String,
    helper: String,
    pin: String,
    // Retain compatibility with an already pinned route from the Python launcher.
    #[serde(default, rename = "python")]
    _prior_launcher: Option<PathBuf>,
    denied: [String; 4],
}

impl Broker {
    fn certificate(&self, home: &Path) -> io::Result<Vec<u8>> {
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
    if selection.catalog_file().is_some() {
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
    if selection.is_campaign() {
        ensure(
            route
                .full_run_evidence_sha256
                .as_deref()
                .is_some_and(|pin| kvalah_transport::parse_certificate_pin(pin).is_ok()),
            "campaign evidence index pin is missing",
        )?;
    } else {
        ensure(
            route.full_run_evidence_sha256.is_none(),
            "limited qualification cannot carry a campaign approval",
        )?;
    }
    if selection == Selection::ScoreUiQualificationV1 {
        let registration = required(dir, "ui-registration.json")?;
        ensure(
            lab::digest(&registration) == ui_qualification::REGISTERED_ADDENDUM,
            "UI admission requires the registered protocol addendum",
        )?;
    }
    let catalog = selection
        .catalog_file()
        .map(|file| {
            dir.read(file, 64 * 1024)
                .map_err(io::Error::other)?
                .ok_or_else(invalid)
        })
        .transpose()?;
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
            (
                Selection::ScoreUiQualificationV1,
                Some(campaign::Cache::Cold),
                ReadGrant::UiQualification(grant),
            ) if grant.role == role => {
                grant.reads == campaign::schedule(&plan, role, campaign::Cache::Cold)?.fetch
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
    pub(super) fn refresh_phone_observation(
        &self,
        authority: &Directory,
        recipe: &Spec,
        session: &lab::Session,
    ) -> io::Result<()> {
        let phone = self.route.peers.get(&Role::S21).ok_or_else(invalid)?;
        phone::refresh_observation(authority, phone, &recipe.packet.protocol, session)
    }

    pub(super) fn phone_status(
        &self,
        authority: &Directory,
        recipe: &Spec,
        session: &lab::Session,
    ) -> io::Result<kvalah_memory_lab::android_control::Status> {
        ensure(
            matches!(
                self.plan.selection,
                Selection::ScoreUiQualificationV1
                    | Selection::ScoreShortCacheV1
                    | Selection::ScoreFour
            ),
            "phone status requires a protected read grant",
        )?;
        phone::qualification_status(
            authority,
            self.route.peers.get(&Role::S21).ok_or_else(invalid)?,
            &recipe.packet.protocol,
            session,
        )
    }

    pub(super) fn qualify_cache_phone(
        &self,
        authority: &Directory,
        recipe: &Spec,
        session: &lab::Session,
        before_submit: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<bool> {
        ensure(
            self.plan.selection == Selection::ScoreShortCacheV1,
            "S21 cache start needs the registered [1,2,3] qualification",
        )?;
        phone::qualify_cache(
            authority,
            self.route.peers.get(&Role::S21).ok_or_else(invalid)?,
            &recipe.packet.protocol,
            session,
            before_submit,
        )
    }

    pub(super) fn phone_wire_anchors(
        &self,
    ) -> io::Result<kvalah_memory_lab::android_wire::Expected> {
        let peer = self.route.peers.get(&Role::S21).ok_or_else(invalid)?;
        Ok(kvalah_memory_lab::android_wire::Expected {
            run: peer.fragment.run().into(),
            pin: peer.peer.clone(),
            subject: peer.fragment.subject()?,
            reservation: self.peer_reservations()?[&Role::S21],
            exporter_binding: None,
        })
    }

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
        if self.plan.selection.catalog_file().is_some() {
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
) -> io::Result<BTreeMap<Role, u64>> {
    let prepared = transfer_plan(path, plan, guard, budget, generation)?;
    Ok(prepared
        .requests
        .into_iter()
        .map(|(role, _, amount)| (role, amount))
        .collect())
}

pub(super) struct TransferAttempt<'a> {
    pub session: &'a lab::Session,
    pub config_pin: &'a str,
    pub deadline: Instant,
    pub probe: bool,
    pub capture: bool,
    pub campaign_start: Option<&'a full_gate::Started>,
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
        config_pin,
        deadline,
        probe,
        capture,
        campaign_start,
    } = attempt;
    let scope = format!("mt01-{}", recipe.packet.mode);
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
    let (capture, captured_request) = if capture {
        let archive = dir
            .child(&capture::directory_name(generation), false)
            .map_err(io::Error::other)?;
        let request = archive
            .read("LAUNCH-REQUEST.json", 8192)
            .map_err(io::Error::other)?
            .ok_or_else(invalid)?;
        archive
            .create_directory("transfer-primary")
            .map_err(io::Error::other)?;
        (
            Some(
                archive
                    .child("transfer-primary", false)
                    .map_err(io::Error::other)?,
            ),
            Some(lab::digest(&request)),
        )
    } else {
        (None, None)
    };
    if let Some(start) = campaign_start {
        start.recheck(dir, &authority)?;
    }
    let mut lease = Lease::take(path, Workload::ModelTransfer)?;
    let setup = (|| {
        lease.require_transfer_drain()?;
        if let Some(prior) = recipe.short_prior.as_ref().filter(|_| !probe) {
            receipt::consume_prior(&authority, prior, session)?;
        }
        dir.create("short-network-consumed", generation.as_bytes())
            .map_err(io::Error::other)?;
        lease.start_meter()?;
        let Some(archive) = &capture else {
            return lab_traffic::reserve_exact(&authority, available, &reservations);
        };
        let reserved = lab_traffic::reserve_exact_recorded(&authority, available, &reservations)?;
        let recorded = (|| {
            let at = kvalah_platform::appcontainer::monotonic_ns()?;
            let row = json!({"schema":2,"role":Role::Msi,"generation":generation,
                "desktop_sha256":plan.route.desktop,"route":plan.route_pin,
                "available":available,"requests":reservations,"write":reserved,
                "reserved_observed_qpc_ns":at.to_string()});
            let reservation = serde_json::to_vec(&row)?;
            archive
                .create("quota-reserved.json", &reservation)
                .map_err(io::Error::other)?;
            let admitted = kvalah_platform::appcontainer::monotonic_ns()?;
            let admission = json!({
                "schema":1, "workload":"model-transfer", "generation":generation,
                "owner_generation":lease.fence_generation(), "root_pid":std::process::id(),
                "request_sha256":captured_request.as_deref().ok_or_else(invalid)?,
                "config":config_pin, "route":plan.route_pin, "consent":session.receipt,
                "reservation_sha256":lab::digest(&reservation), "observed_qpc_ns":admitted.to_string(),
            });
            archive
                .create(
                    crate::memory_evidence::capture_admission::MEMBER,
                    &serde_json::to_vec(&admission)?,
                )
                .map_err(io::Error::other)
        })();
        if let Err(error) = recorded {
            // No receiver has been started, so there can be no wire charge.
            for (key, _) in &reservations {
                lab_traffic::finish(&authority, key, 0)?;
            }
            return Err(error);
        }
        Ok(())
    })();
    if let Err(error) = setup {
        lease.quiesced()?;
        return Err(error);
    }

    let mut transcripts = BTreeMap::new();
    let mut failure = (|| {
        if let Some(start) = campaign_start {
            start.record_transfer_admission(
                dir,
                &authority,
                capture.as_ref().ok_or_else(invalid)?,
                captured_request.as_deref().ok_or_else(invalid)?,
            )?;
        }
        Ok::<_, io::Error>(())
    })()
    .err();
    for (role, key, limit) in requests {
        let settle = |rx: u64,
                      tx: u64,
                      receiver_attempted: bool,
                      drained: Option<io::Result<u64>>|
         -> io::Result<io::Result<()>> {
            let actual = rx.checked_add(tx).ok_or_else(invalid)?;
            let Some(archive) = &capture else {
                lab_traffic::finish(&authority, &key, actual)?;
                return Ok(Ok(()));
            };
            let write = lab_traffic::finish_recorded(&authority, &key, actual)?;
            let settled_qpc = kvalah_platform::appcontainer::monotonic_ns();
            Ok((|| {
                let drained_qpc = drained.transpose()?.map(|at| at.to_string());
                let row = json!({"schema":2,"role":role,"generation":generation,"route":plan.route_pin,
                    "desktop_sha256":plan.route.desktop,
                    "run":plan.route.peers[&role].fragment.run(),"operation":key,"reserved":limit,
                    "receiver_attempted":receiver_attempted,"rx":rx,"tx":tx,"write":write,
                    "receiver_drained_observed_qpc_ns":drained_qpc,
                    "settled_observed_qpc_ns":settled_qpc?.to_string()});
                archive
                    .create(
                        &format!("quota-settled-{}.json", role.name()),
                        &serde_json::to_vec(&row)?,
                    )
                    .map_err(io::Error::other)
            })())
        };
        if failure.is_some() {
            if let Err(error) = settle(0, 0, false, None)? {
                eprintln!("short {} zero-wire evidence failed: {error}", role.name());
            }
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
            fragment::Ticket {
                profile: path,
                scope: &scope,
                config: config_pin,
                generation,
                provider: Some(role),
                cpu,
                deadline,
            },
            Arc::clone(&wire),
            gate,
            if probe {
                fragment::Start::CheckOnly
            } else {
                fragment::Start::Page
            },
        )?;
        let drained = capture
            .as_ref()
            .map(|_| kvalah_platform::appcontainer::monotonic_ns());
        // The receiver Job has drained and its signed terminal witness was
        // checked. Keep the primary records before the next peer runs.
        // Settle the wire reservation even if evidence storage fails.
        let verdict = verdict.and_then(|transcript| {
            if !probe && let Some(archive) = &capture {
                capture::record_peer_wire(archive, role, &sandbox.leaf, &transcript)?;
            }
            Ok(transcript)
        });
        let (rx, tx) = wire.traffic();
        let recorded = settle(rx, tx, true, drained)?;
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
        if let Err(error) = recorded {
            eprintln!("short {} quota evidence failed: {error}", role.name());
            failure.get_or_insert(error);
        }
    }
    if let Some(error) = failure {
        release_transfer(lease, capture.as_ref(), generation)?;
        return Err(error);
    }
    if probe {
        release_transfer(lease, capture.as_ref(), generation)?;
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
        (cpu, deadline),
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
            release_transfer(lease, capture.as_ref(), generation)?;
            publication
        }
    }
}

fn release_transfer(lease: Lease, capture: Option<&Directory>, generation: &str) -> io::Result<()> {
    let owner_generation = lease.fence_generation();
    // quiesced consumes the lease, including the resource lock, after the
    // ownership fence and budget are persisted.
    lease.quiesced()?;
    if let Some(capture) = capture
        && let Err(error) = crate::memory_evidence::capture_admission::record_release(
            capture,
            generation,
            owner_generation,
        )
    {
        eprintln!("protected transfer release capture failed: {error}");
    }
    Ok(())
}

type PeerTranscripts = BTreeMap<Role, Vec<Value>>;
type SealedPage = (Value, Vec<u8>);

struct BrokerJob {
    pid: u32,
    parent_pid: u32,
    launch: Value,
    terminal: Value,
    result: io::Result<()>,
}

fn run_broker_job(
    broker: &Broker,
    home: &Path,
    generation: &str,
    budget: (u8, Instant),
    guard: &mut impl FnMut(LabRole) -> io::Result<()>,
) -> io::Result<BrokerJob> {
    let (cpu, latest) = budget;
    guard(LabRole::Read)?;
    ensure(
        broker.denied.iter().all(|path| Path::new(path).is_file()),
        "broker denial controls are missing before launch",
    )?;
    let image = home.join("kvalah-memory-lab.exe");
    // Deny concurrent writes or replacement while Windows opens the checked image.
    let image_lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&image)?;
    let metadata = image_lock.metadata()?;
    ensure(
        metadata.is_file()
            && metadata.file_attributes() & 0x400 == 0
            && metadata.len() <= 64 << 20
            && sha256_reader(&image_lock)?.to_string() == broker.helper,
        "isolated broker image changed before process creation",
    )?;
    guard(LabRole::Read)?;
    let deadline = latest.min(Instant::now() + BROKER_WINDOW);
    ensure(
        Instant::now() < deadline,
        "short broker authorization expired before launch",
    )?;
    let parent_pid = std::process::id();
    let child = appcontainer::Process::start(appcontainer::Launch {
        package: &broker.package,
        executable: &image,
        working_directory: home,
        arguments: &[OsStr::new("assemble-short")],
        environment: appcontainer::laboratory_environment(home)?,
        cpu_percent: cpu,
        process_memory: BROKER_MEMORY_LIMIT_BYTES,
    })?;
    let pid = child.pid();
    let launch = json!({
        "appcontainer_launch": true, "pid":pid, "parent":parent_pid,
        "creation_ticks":child.creation_ticks().to_string(), "binary_sha256":broker.helper,
        "appcontainer_sid_sha256":lab::digest(child.sid_bytes()),
        "capabilities":0, "handles":0, "cpu_pct":cpu, "job_member_count":1,
        "memory_limit_bytes":BROKER_MEMORY_LIMIT_BYTES, "action":"assemble-short",
        "no_child_process_creation":true, "detached":true,
        "generation":generation, "boot_ms":kvalah_platform::kernel_uptime_ms(),
        "before_resume_ns":child.before_resume().0, "denial_controls_present":true,
    });
    eprintln!("{launch}");
    let (result, drained, exit_observed_ns) = loop {
        let status = guard(LabRole::Read).and_then(|()| {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "isolated short broker deadline",
                ));
            }
            child.try_wait()
        });
        match status {
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Ok(Some(code)) => {
                let exit_observed_ns = appcontainer::monotonic_ns();
                let drained = child.drain(deadline)?;
                let result = if code == 0 {
                    Ok(())
                } else {
                    Err(io::Error::other(format!(
                        "isolated short broker exited with status {code}"
                    )))
                };
                break (result, drained, Some(exit_observed_ns?));
            }
            Err(error) => {
                // Cleanup has its own finite observation window. Launch permission has expired.
                let drained = child.terminate(Instant::now() + Duration::from_secs(3))?;
                break (Err(error), drained, None);
            }
        }
    };
    let terminal = json!({
        "appcontainer_terminal":true, "pid":pid, "exit":child.try_wait()?.ok_or_else(invalid)?,
        "job_member_count":drained.members, "job_active":0, "job_drained":true,
        "job_rechecks":drained.rechecks, "generation":generation,
        "boot_ms":kvalah_platform::kernel_uptime_ms(), "exit_observed_ns":exit_observed_ns,
        "job_empty_observed_ns":appcontainer::monotonic_ns()?,
    });
    eprintln!("{terminal}");
    if result.is_err() {
        let diagnostic = Directory::open(home).and_then(|dir| dir.read(BROKER_FAILURE_FILE, 4096));
        if let Ok(Some(raw)) = diagnostic
            && let Ok(report) = serde_json::from_slice::<Value>(&raw)
            && report["pid"] == pid
        {
            eprintln!(
                "{}",
                json!({"appcontainer_failure":true, "generation":generation, "broker":report})
            );
        }
    }
    Ok(BrokerJob {
        pid,
        parent_pid,
        launch,
        terminal,
        result,
    })
}

fn assemble(
    recipe: &Spec,
    run: &Admission,
    mut logs: PeerTranscripts,
    budget: (u8, Instant),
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
            let filename = run.plan.selection.catalog_file().ok_or_else(invalid)?;
            exclusive(&input.join(filename), raw)?;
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
                ui_registration: (run.plan.selection == Selection::ScoreUiQualificationV1)
                    .then(|| ui_qualification::REGISTERED_ADDENDUM.to_owned()),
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
    let BrokerJob {
        pid,
        parent_pid,
        launch,
        terminal,
        result,
    } = run_broker_job(&run.route.broker, broker, generation, budget, guard)?;
    Ok((|| {
        let observations = capture.map(|capture| {
            capture.create(
                "broker-observations.ndjson",
                format!("{launch}\n{terminal}\n").as_bytes(),
            )
        });
        result?;
        if let Some(written) = observations {
            written.map_err(io::Error::other)?;
        }
        let directory = broker.join("pages-ready");
        let seal = read_regular(&directory.join("proof.json"), run.proof_limit())?;
        let proof = verify_page_proof(&run.broker_certificate, &seal)?;
        ensure(
            proof["pid"] == pid
                && proof["generation"] == generation
                && proof["denials"]
                    .as_array()
                    .is_some_and(|list| list.len() == 4 && list.iter().all(|e| e["code"] == 5)),
            "signed page proof differs from the isolated broker observation",
        )?;
        let first = run
            .plan
            .pages
            .first()
            .and_then(|page| page.positions.first())
            .ok_or_else(invalid)?;
        let store_read: short_pages::StoreReadObservation =
            serde_json::from_value(proof["first_store_read"].clone())?;
        store_read.verify(pid, &first.object)?;
        store_read.verify_qpc_lifetime(
            launch["before_resume_ns"].as_u64().ok_or_else(invalid)?,
            terminal["exit_observed_ns"].as_u64().ok_or_else(invalid)?,
            terminal["job_empty_observed_ns"]
                .as_u64()
                .ok_or_else(invalid)?,
        )?;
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
                "pid":pid,"parent_pid":parent_pid,"image":run.route.broker.helper,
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

#[cfg(test)]
#[test]
#[ignore = "disposable AppContainer and original short broker archive"]
fn native_broker_replays_archived_short_readings() -> io::Result<()> {
    use kvalah_memory_lab::{short_campaign::verify_cuda_bind, short_pages::StoreReadObservation};

    let setting = |name| std::env::var(name).map_err(io::Error::other);
    let package = setting("MT013_OFFLINE_BROKER_PACKAGE")?;
    let helper = setting("MT013_OFFLINE_BROKER_IMAGE_SHA256")?;
    let home = fragment::package_home(&package)?;
    let archived = PathBuf::from(setting("MT013_OFFLINE_BROKER_EXPECTED_PAGE_PROOF")?);
    let archive: Value = serde_json::from_slice(&read_regular(&archived, MAX_PROOF)?)?;
    let request: BrokerRequest =
        serde_json::from_slice(&read_regular(&home.join("short-broker.json"), MAX_PROOF)?)?;
    ensure(
        !home.join("identity.der").try_exists()?,
        "expected a fresh broker test package",
    )?;
    let executable = home.join("kvalah-memory-lab.exe");
    ensure(
        fragment::digest_file(&executable)? == helper,
        "offline helper image differs",
    )?;
    let init = appcontainer::Process::start(appcontainer::Launch {
        package: &package,
        executable: &executable,
        working_directory: &home,
        arguments: &[OsStr::new("init")],
        environment: appcontainer::laboratory_environment(&home)?,
        cpu_percent: 25,
        process_memory: BROKER_MEMORY_LIMIT_BYTES,
    })?;
    init.drain(Instant::now() + Duration::from_secs(5))?;
    ensure(
        init.try_wait()? == Some(0),
        "test broker identity initialization failed",
    )?;
    let cert = read_regular(&home.join("identity.der"), 1024)?;
    let broker = Broker {
        package,
        helper,
        pin: lab::digest(&cert),
        _prior_launcher: None,
        denied: request.denied,
    };
    let job = run_broker_job(
        &broker,
        &home,
        &request.generation,
        (25, Instant::now() + Duration::from_secs(5)),
        &mut |_| Ok(()),
    )?;
    assert_eq!(job.terminal["job_active"], 0);
    assert_eq!(job.launch["handles"], 0);
    if std::env::var_os("MT013_OFFLINE_BROKER_REJECTED").as_deref() == Some(OsStr::new("1")) {
        assert!(job.result.is_err());
        assert!(!home.join("pages-ready").try_exists()?);
        let raw = read_regular(&home.join(BROKER_FAILURE_FILE), 4096)?;
        let failure: Value = serde_json::from_slice(&raw)?;
        assert_eq!(failure["pid"], job.pid);
        assert_eq!(failure["phase"], "provider-transcripts");
        return Ok(());
    }
    job.result?;
    let sealed = read_regular(&home.join("pages-ready/proof.json"), MAX_PROOF)?;
    let proof = verify_page_proof(&cert, &sealed)?;
    assert_eq!(proof["pid"], job.pid);
    assert_ne!(request.generation, archive["generation"]);
    assert_eq!(proof["generation"], request.generation);
    assert_eq!(proof["route"], archive["route"]);
    let mut expected_pages = archive["pages"].clone();
    for page in expected_pages.as_array_mut().ok_or_else(invalid)? {
        for position in page["positions"].as_array_mut().ok_or_else(invalid)? {
            if position["read"].get("generation").is_some() {
                position["read"]["generation"] = json!(request.generation);
            }
        }
    }
    assert_eq!(proof["pages"], expected_pages);
    let page = &proof["pages"][0];
    let first = page["positions"][0]["object"]
        .as_str()
        .ok_or_else(invalid)?;
    let store_read: StoreReadObservation =
        serde_json::from_value(proof["first_store_read"].clone())?;
    store_read.verify(job.pid, first)?;
    let page = read_regular(&home.join("pages-ready/page-0"), 192 * SIZE)?;
    verify_cuda_bind(&short_campaign::cuda_bind_bytes(&proof)?, &[page])?;
    Ok(())
}
