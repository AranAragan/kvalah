//! Pull-only transfer in an operator-bound Pair session. The source and cache
//! are separate directory capabilities. No file name ever arrives from a peer.
use super::*;
pub(super) mod accepted;
mod observation;
mod reconcile;
mod renewal;
pub(super) mod step;
mod supervisor;
pub(super) use observation::Trace;
// The hosted workspace runs with --include-ignored. Private replay inputs
// are available only in the explicitly enabled operator build.
#[cfg(all(test, feature = "lab-engine"))]
mod tests;

#[test]
fn reject_ambiguous_envelopes_and_malformed_part_requests() {
    // Invalid wire fragments only. No identity or model fixture is required.
    for raw in [
        r#"{"grant":"","object":0,"index":-1}"#,
        r#"{"grant":"","object":0,"index":1,"index":2}"#,
        r#"{"grant":"","object":0,"index":0,"path":""}"#,
        r#"{"grant":"","object":18446744073709551616,"index":0}"#,
    ] {
        assert!(serde_json::from_str::<Pull>(raw).is_err());
    }
    assert!(
        serde_json::from_str::<Signed>(r#"{"payload":"","signature":"","leaf":"","scope":""}"#)
            .is_err()
    );
    assert!(!finite_fp16(&[]));
    assert!(!finite_fp16(&[0]));
}
use kvalah_coordinator::paired::engine01::tail;
use kvalah_storage::{StreamLayout, StreamStore, StreamTimings};
use kvalah_transport::duplex::window;
use kvalah_transport::traffic::{AUTOMATIC_START_PART_BYTES, TrafficController};
use ring::signature::ECDSA_P256_SHA256_ASN1;
use serde::de::DeserializeOwned;
use std::time::{SystemTime, UNIX_EPOCH};

const SOURCE: &str = "fdf756fa7fcbe7404d5c60e26bff1a0c8b8aa1f72ced49e7dd0210fe288fb7fe";
const TOKENIZER: &str = "c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539";
const REV: &str = "7ae557604adf67be50417f59c2c2f167def9a775";
const LICENSE: &str = "832dd9e00a68dd83b3c3fb9f5588dad7dcf337a0db50f7d9483f310cd292e92e";
const ARTIFACTS: [&str; 4] = ["LICENSE", "manifest.json", "tail.safetensors", "x02.bin"];
const WEIGHT_BYTES: u64 = 391_575_856;
fn sizes(shard: usize) -> [u64; 4] {
    [11343, 11238, WEIGHT_BYTES, activation_bytes(shard) as u64]
}
const CAP: u64 = 410 << 20;
const FRAME: usize = 512 << 10;
const VERSION: &str = "kvalah.en.delivery/2.1";
const NOTICE: &str = "Qwen2.5-0.5B-Instruct, Apache-2.0, modified subset BF16 layers 20..24 + final norm + shared table. L. S. Benitez Pereira, Classification of IT Support Tickets, doi:10.5281/zenodo.7648117 CC BY 4.0 https://creativecommons.org/licenses/by/4.0/ screened, shortened and encoded.";
fn check(ok: bool) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::Error::other("delivery contract denied"))
    }
}
fn finite_fp16(raw: &[u8]) -> bool {
    let (values, tail) = raw.as_chunks::<2>();
    !values.is_empty()
        && tail.is_empty()
        && values
            .iter()
            .all(|pair| u16::from_le_bytes(*pair) & 0x7c00 != 0x7c00)
}
pub(super) fn now() -> io::Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| invalid())?
        .as_secs())
}
fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}
fn encode<T: Serialize>(v: &T) -> io::Result<Vec<u8>> {
    Ok(serde_json::to_vec(v)?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Registration {
    endpoint: SocketAddrV4,
    worker: Ipv4Addr,
    members: [String; 3],
    slot: usize,
    coordinator: bool,
    quota: u64,
    runtime: String,
    #[serde(default)]
    recovery: bool,
    #[serde(default)]
    tandem: bool,
}
impl Registration {
    pub(super) fn scope(&self) -> io::Result<&'static str> {
        check(
            (!self.tandem || (self.coordinator && !self.recovery))
                && self.endpoint.ip().is_private()
                && self.endpoint.port() >= 1024
                && self.worker.is_private()
                && self.worker != *self.endpoint.ip()
                && (1..=2).contains(&self.slot)
                && self
                    .members
                    .iter()
                    .enumerate()
                    .all(|(i, id)| hex(id, 64) && !self.members[..i].contains(id))
                && self.quota >= CAP
                && self.quota <= 2 * CAP
                && hex(&self.runtime, 64)
                && if self.coordinator {
                    cfg!(windows)
                } else {
                    (self.slot == 1 && cfg!(windows))
                        || (self.slot == 2 && cfg!(target_os = "macos"))
                },
        )?;
        Ok(if self.tandem {
            "en-dual-serve/2"
        } else if self.coordinator {
            if self.recovery {
                "en-resume-serve/2"
            } else {
                "en-serve/2"
            }
        } else {
            self.pull_scope()
        })
    }
    pub(super) fn local_identity(&self, d: &Directory) -> io::Result<()> {
        self.scope()?;
        check(self.local() == lab::digest(&required(d, "leaf.der")?))
    }
    fn local(&self) -> &str {
        &self.members[if self.coordinator { 0 } else { self.slot }]
    }
    fn peer(&self) -> &str {
        &self.members[if self.coordinator { self.slot } else { 0 }]
    }
}
pub(super) struct Context<'a> {
    pub path: &'a Path,
    pub d: &'a Directory,
    pub registration: Registration,
    pub pin: String,
    pub session: lab::Session,
    pub leg: u8,
    pub batch: u8,
    pub trace: Trace,
    pub shared: Option<TrafficController>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Signed {
    leaf: String,
    payload: String,
    signature: String,
}

fn preimage(raw: &[u8]) -> Vec<u8> {
    let mut bytes = b"kvalah\0en-delivery-v2\0".to_vec();
    bytes.extend_from_slice(raw);
    bytes
}
impl Signed {
    fn verify<T: DeserializeOwned>(&self, pin: &str, client: bool) -> io::Result<T> {
        let decode = |s: &str| STANDARD.decode(s).map_err(|_| invalid());
        let leaf = decode(&self.leaf)?;
        check(leaf.len() <= 16384)?;
        let point = kvalah_transport::paired_receipt_key(&leaf, pin, client).ok_or_else(invalid)?;
        let bytes = decode(&self.payload)?;
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, point)
            .verify(&preimage(&bytes), &decode(&self.signature)?)
            .map_err(|_| invalid())?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    framing: Option<String>,
    previous: Option<String>,
    leg: u8,
    version: String,
    binding: String,
    sender: String,
    receiver: String,
    session: u64,
    expires: u64,
    scope: String,
    free: u64,
    quota: u64,
    runtime: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Prefix {
    schema: String,
    dataset: String,
    packet: Batch,
    activation: String,
    backend: String,
    runtime: String,
    model: String,
    tokenizer: String,
    session: u64,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    leg: u8,
    version: String,
    hello: String,
    issuer: String,
    recipient: String,
    generation: u64,
    issued: u64,
    deadline: u64,
    // Legacy envelopes are readable for private replay, never executable.
    #[serde(default)]
    worker_generation: u64,
    #[serde(default)]
    job_until: u64,
    job: String,
    attempt: u32,
    round: u8,
    shard: u8,
    contract: String,
    source_commit: String,
    producer_binary: String,
    prefix: Prefix,
    layout: [StreamLayout; 4],
    layouts: [String; 4],
    budget: u64,
}
fn contract(shard: usize) -> io::Result<String> {
    Ok(lab::digest(&encode(&read_terms(shard))?))
}
fn read_terms(shard: usize) -> Value {
    json!({"model":"Qwen/Qwen2.5-0.5B-Instruct","revision":REV,
     "config":"18e18afcaccafade98daf13a54092927904649e1dd4eba8299ab717d5d94ff45",
     "subset":tail::FILE,"tensors":tail::MANIFEST,"cut":20,"weights":"BF16","input":"little-endian FP16 [8,n,896]",
     "positions":"0..length, right pad, causal, columns length-2 and length-1","supervised":16,
     "dataset":DATASET,"descriptor":DESCRIPTORS[shard],"rights":"exactly four objects, read and verify only, no execution, no offline, no update",
     "quota":CAP,"max_buffer":FRAME,"manifest":"safetensors/1","notice":NOTICE,"license":LICENSE,
     "steps":0,"batch":8,"rank":8,"alpha":16,"optimizer":"disabled","parent":null,
     "replay":"resume verified parts only","validator":"en-bf16/2"})
}
impl Prefix {
    fn verify(&self, shard: usize) -> io::Result<()> {
        self.packet.verify(shard)?;
        check(
            self.schema == "kvalah.prefix/2"
                && self.dataset == DATASET
                && self.model == SOURCE
                && self.tokenizer == TOKENIZER
                && self.session != 0
                && self.backend == "CUDA"
                && !self.runtime.is_empty()
                && hex(&self.activation, 64),
        )
    }
}
impl Grant {
    fn within_window(&self, clock: u64) -> bool {
        self.issued <= clock.saturating_add(5) && self.deadline > clock.saturating_add(5)
    }
    fn verify(&self, reg: &Registration, h: &Signed, hello: &Hello) -> io::Result<()> {
        check(self.round < 3 && (reg.recovery || self.round == 0))?;
        let shard = reg.slot - 1 + 2 * usize::from(self.round);
        self.prefix.verify(shard)?;
        let clock = now()?;
        self.validate_at(reg, h, hello, shard, clock)
    }
    fn validate_at(
        &self,
        reg: &Registration,
        h: &Signed,
        hello: &Hello,
        shard: usize,
        clock: u64,
    ) -> io::Result<()> {
        check(
            self.version == VERSION
                && self.hello == lab::digest(&encode(h)?)
                && self.issuer == reg.members[0]
                && self.recipient == reg.members[reg.slot]
                && self.generation != 0
                && self.within_window(clock)
                && self.worker_generation == hello.session
                && self.deadline <= self.job_until
                && self.job_until <= hello.expires
                && self.job_until <= self.issued.saturating_add(5400)
                && self.deadline > self.issued
                && self.deadline - self.issued <= 1800
                && self.deadline <= hello.expires
                && hex(&self.job, 64)
                && self.leg == hello.leg
                && if reg.recovery {
                    (1..=supervisor::MAX_LEGS).contains(&self.leg)
                } else {
                    self.leg == 0
                }
                && (1..=u32::from(self.leg.max(1))).contains(&self.attempt)
                && usize::from(self.shard) == reg.slot - 1
                && self.contract == contract(shard)?
                && hex(&self.source_commit, 40)
                && hex(&self.producer_binary, 64)
                && self.budget == sizes(shard).iter().sum::<u64>(),
        )?;
        let pins = [LICENSE, tail::MANIFEST, tail::FILE, &self.prefix.activation];
        for (i, l) in self.layout.iter().enumerate() {
            check(
                l.bytes == sizes(shard)[i]
                    && l.chunk_bytes == AUTOMATIC_START_PART_BYTES
                    && l.sha256.to_string() == pins[i]
                    && l.digest().map_err(io::Error::other)?.to_string() == self.layouts[i],
            )?;
        }
        Ok(())
    }
}

fn send<T: Serialize>(s: &mut Pair, v: &T) -> io::Result<()> {
    let bytes = encode(v)?;
    check(bytes.len() <= FRAME)?;
    s.write_all(&(bytes.len() as u32).to_be_bytes())?;
    s.write_all(&bytes)?;
    s.flush()
}
fn recv<T: DeserializeOwned>(s: &mut Pair) -> io::Result<T> {
    let mut buf = [0; 4];
    s.read_exact(&mut buf)?;
    let len = u32::from_be_bytes(buf) as usize;
    check((1..=FRAME).contains(&len))?;
    let mut bytes = vec![0; len];
    s.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pull {
    grant: String,
    object: usize,
    index: Option<usize>,
    durable: Option<usize>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ready {
    version: String,
    job: String,
    grant: String,
    binding: String,
    generation: u64,
    checked: [String; 4],
    received: [u64; 4],
    reused: [usize; 4],
    tensors: u8,
    elapsed_us: u64,
    tls: (u64, u64),
    complete: u64,
}

impl Ready {
    // A re-opened receipt has no live sender counters. The only short part is
    // the last one. It is either newly received or among the verified reuses.
    fn valid_amounts(&self, grant: &Grant) -> bool {
        grant.layout.iter().enumerate().all(|(i, layout)| {
            let reused = self.reused[i];
            let received = self.received[i];
            if layout.validate().is_err()
                || reused > layout.parts.len()
                || received > layout.bytes
                || (grant.leg <= 1 && reused != 0)
            {
                return false;
            }
            let fresh = layout.parts.len() - reused;
            let n = layout.chunk_bytes;
            // A validated layout bounds both products by the object plus one part.
            received.checked_add(reused as u64 * n) == Some(layout.bytes)
                || received == fresh as u64 * n
        })
    }
}
impl Context<'_> {
    fn active(&self, until: u64) -> io::Result<()> {
        self.timed_admission(until)
    }
    fn sign<T: Serialize + DeserializeOwned>(&self, v: &T) -> io::Result<Signed> {
        let r = &self.registration;
        sign_device(self.d, r.local(), !r.coordinator, v)
    }
    fn save<T: Serialize>(&self, name: &str, v: &T) -> io::Result<()> {
        self.d
            .create(&self.label(name), &encode(v)?)
            .map_err(io::Error::other)
    }

    /// Two independently consented, non-restarting servers live in one
    /// process. A scoped join holds the single host lock even on unwind.
    pub(super) fn tandem(mut self, other: &OsStr) -> io::Result<()> {
        let path = Path::new(other);
        check(self.registration.tandem && path.is_absolute())?;
        let d = Directory::open(path).map_err(io::Error::other)?;
        check(
            self.d.identity().map_err(io::Error::other)?
                != d.identity().map_err(io::Error::other)?
                && d.read("pair.json", 16384)
                    .map_err(io::Error::other)?
                    .is_none(),
        )?;
        let cfg = required(&d, "engine02.json")?;
        let Profile::Delivery { registration } = serde_json::from_slice(&cfg)? else {
            return Err(invalid());
        };
        let pin = lab::digest(&cfg);
        registration.local_identity(&d)?;
        let session = lab::check(path, &pin, registration.scope()?, false)?;
        let a = &self.registration;
        let b = &registration;
        check(
            b.tandem
                && a.slot == 1
                && b.slot == 2
                && a.members == b.members
                && a.worker != b.worker
                && a.endpoint.ip() == b.endpoint.ip()
                && a.endpoint.port() != b.endpoint.port(),
        )?;
        self.active(self.session.expires)?;
        let _guard = lab::delivery_lane(self.path)?;
        let shared = TrafficController::automatic();
        self.shared = Some(shared.clone());
        let sibling = Context {
            path,
            d: &d,
            registration,
            pin,
            session,
            leg: 0,
            batch: 0,
            trace: Trace::new()?,
            shared: Some(shared),
        };
        let runtime = tokio::runtime::Handle::current();
        std::thread::scope(|group| {
            let task = group.spawn(move || {
                let _runtime = runtime.enter();
                sibling.run(OsStr::new("--engine-deliver"))
            });
            let first = self.run(OsStr::new("--engine-deliver"));
            let second = task.join().map_err(|_| invalid())?;
            first.and(second)
        })
    }
    pub(super) fn run(mut self, mode: &OsStr) -> io::Result<()> {
        check(if self.shared.is_some() {
            self.registration.tandem && mode == "--engine-deliver"
        } else {
            !self.registration.tandem || mode == "--engine-inspect"
        })?;
        if mode == "--engine-transfer" {
            self.child()?;
        } else if self.registration.recovery && mode != "--engine-inspect" {
            check(if self.registration.coordinator {
                mode == "--engine-deliver"
            } else {
                mode == "--engine-worker"
            })?;
            return self.supervise();
        }
        let internal = mode == "--engine-transfer" && self.registration.recovery;
        let r = &self.registration;
        check(
            internal
                || if r.coordinator {
                    mode == "--engine-deliver" || mode == "--engine-inspect"
                } else {
                    mode == "--engine-worker"
                },
        )?;
        let guard = self
            .d
            .lock_file("delivery.lock")
            .map_err(io::Error::other)?;
        guard.try_lock().map_err(io::Error::other)?;
        self.active(self.session.expires)?;
        let _lane = if self.shared.is_none() && r.coordinator && mode != "--engine-inspect" {
            Some(lab::delivery_lane(self.path)?)
        } else {
            None
        };
        if !r.coordinator && self.leg <= 1 {
            check(
                !self
                    .d
                    .entries_bounded(256)
                    .map_err(io::Error::other)?
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case("cache")),
            )?;
        }
        if mode == "--engine-inspect" && r.recovery {
            for batch in 0..3 {
                self.batch = batch;
                self.observed(mode)?;
            }
            return Ok(());
        }
        self.observed(mode)
    }

    fn exchange(&self, mode: &OsStr) -> io::Result<()> {
        let r = &self.registration;
        let start = Instant::now();
        self.active(self.session.expires)?;
        let leaf = required(self.d, "leaf.der")?;
        check(lab::digest(&leaf) == r.local())?;
        let mut binary = File::open(std::env::current_exe()?)?;
        let mut digest = Sha256::new();
        let mut buffer = vec![0; 128 << 10];
        loop {
            let n = binary.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            digest.update(&buffer[..n]);
        }
        let runtime = hex_digest(digest);
        if !r.coordinator {
            check(runtime == r.runtime)?
        }
        if mode == "--engine-inspect" {
            let prefix: Prefix =
                serde_json::from_slice(&required(self.d, &self.source_name("prefix.json"))?)?;
            let shard = self.descriptor();
            prefix.verify(shard)?;
            self.sign(&prefix)?;
            let input = self
                .d
                .read(
                    &self.source_name(ARTIFACTS[3]),
                    activation_bytes(shard) as u64,
                )
                .map_err(io::Error::other)?
                .ok_or_else(invalid)?;
            check(finite_fp16(&input) && lab::digest(&input) == prefix.activation)?;
            let mut weights = self.d.open_file(ARTIFACTS[2]).map_err(io::Error::other)?;
            verify_weights(&mut weights, &required(self.d, ARTIFACTS[1])?, || {
                self.active(self.session.expires)
            })?;
            for (i, name) in ARTIFACTS.iter().enumerate() {
                let mut file = self
                    .d
                    .open_file(&self.source_name(name))
                    .map_err(io::Error::other)?;
                let layout = StreamLayout::index_preferred(
                    &mut file,
                    sizes(shard)[i],
                    AUTOMATIC_START_PART_BYTES,
                )
                .map_err(io::Error::other)?;
                check(
                    layout.bytes == sizes(shard)[i]
                        && layout.sha256.to_string()
                            == [LICENSE, tail::MANIFEST, tail::FILE, &prefix.activation][i],
                )?;
                println!(
                    "{}",
                    json!({"object":i,"parts":layout.parts.len(),"bytes":layout.bytes,"layout":layout.digest().map_err(io::Error::other)?.to_string()})
                );
            }
            return Ok(());
        }
        self.save("opening.json",&json!({"at":now()?,"binary":runtime,"pid":std::process::id(),"batch":self.batch,
            "before": self.d.entries_bounded(256).map_err(io::Error::other)?.iter().map(|(k,_)|k).collect::<Vec<_>>()}))?;
        let mut socket = self.connect()?;
        self.trace.event("signed_request");
        let anchor = Instant::now();
        self.active(self.session.expires)?;
        let binding = lab::digest(&socket.binding());
        let hello: Signed = if r.coordinator {
            recv(&mut socket)?
        } else {
            let free = self
                .d
                .available_space()
                .map_err(io::Error::other)?
                .min(u64::MAX as u128) as u64;
            check(free >= CAP)?;
            let h = self.sign(&Hello {
                framing: Some(window::VERSION.into()),
                leg: self.leg,
                previous: self.previous()?.map(|(pin, _)| pin),
                version: VERSION.into(),
                binding: binding.clone(),
                sender: r.local().into(),
                receiver: r.peer().into(),
                session: self.session.generation,
                expires: self.session.expires,
                scope: r.scope()?.into(),
                free,
                quota: r.quota,
                runtime,
            })?;
            send(&mut socket, &h)?;
            h
        };
        let request: Hello = hello.verify(&r.members[r.slot], true)?;
        check(
            request.version == VERSION
                && request.framing.as_deref() == Some(window::VERSION)
                && request.binding == binding
                && request.sender == r.members[r.slot]
                && request.receiver == r.members[0]
                && request.expires > now()?
                && request.session != 0
                && request.scope == r.pull_scope()
                && request.leg == self.leg
                && request.previous == self.previous()?.map(|(pin, _)| pin)
                && request.free >= CAP
                && request.quota == r.quota
                && request.runtime == r.runtime,
        )?;
        self.save("request.json", &hello)?;
        self.trace.event("grant");
        let signed: Signed = if r.coordinator {
            let grant = self.grant(&hello, &request)?;
            grant.verify(r, &hello, &request)?;
            self.sign(&grant)?
        } else {
            recv(&mut socket)?
        };
        let grant: Grant = signed.verify(&r.members[0], false)?;
        grant.verify(r, &hello, &request)?;
        self.active(grant.deadline)?;
        self.trace.bind(&grant, anchor)?;
        self.check_continuity(&grant)?;
        if let Some((_, old)) = self.previous()? {
            // The real previous grant cannot authorize the new signed request.
            check(old.verify(r, &hello, &request).is_err())?;
            self.trace.event("stale_grant_denied");
        }
        self.save("grant.json", &signed)?;
        let pin = lab::digest(&encode(&signed)?);
        let mut sent = None;
        let receipt: Signed = if r.coordinator {
            send(&mut socket, &signed)?;
            let result = self.serve(&mut socket, &grant, &pin);
            sent = Some(self.transfer_result(&grant, &pin, result)?);
            recv(&mut socket)?
        } else {
            let result = self.download(&mut socket, &grant, &pin, start);
            let ready = self.transfer_result(&grant, &pin, result)?;
            self.sign(&ready)?
        };
        self.trace.event("receipt");
        let verified: Ready = receipt.verify(&r.members[r.slot], true)?;
        check(
            sent.is_none_or(|(bytes, reused)| {
                verified.received == bytes && verified.reused == reused
            }) && verified.version == VERSION
                && verified.job == grant.job
                && verified.grant == pin
                && verified.binding == binding
                && verified.generation == request.session
                && verified.tensors == 50
                && verified.checked == grant.layouts
                && verified.complete <= grant.deadline
                && verified.complete >= grant.issued.saturating_sub(5)
                && verified.valid_amounts(&grant),
        )?;
        self.active(grant.deadline)?;
        self.save("delivered.json", &receipt)?;
        let ack = lab::digest(&encode(&receipt)?);
        self.trace.event("ack");
        if !r.coordinator {
            send(&mut socket, &receipt)?;
        }
        let (tls, replay) = if r.recovery && self.batch == 0 {
            // Fault at the durable, verified receipt boundary, before ACK.
            if !r.coordinator {
                let mut byte = [0];
                match socket.read(&mut byte) {
                    Ok(0) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::UnexpectedEof
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::ConnectionAborted
                        ) => {}
                    _ => return Err(io::Error::other("expected acknowledgement loss")),
                }
            }
            let tls = socket.traffic();
            drop(socket);
            self.save(
                "ack-loss.json",
                &json!({"receipt":ack,"elapsed_us":start.elapsed().as_micros()}),
            )?;
            (tls, Some(self.reconcile(&grant, &verified, &ack)?))
        } else {
            if r.coordinator {
                send(&mut socket, &ack)?;
            } else {
                check(recv::<String>(&mut socket)? == ack)?;
            }
            (socket.traffic(), None)
        };
        self.active(grant.deadline)?;
        self.save(
            "finished.json",
            &json!({"elapsed_us":start.elapsed().as_micros(),"tls":tls,"replay_tls":replay,
            "receipt":ack,"at":now()?,"batch":self.batch,"job":grant.job,"pid":std::process::id()}),
        )?;
        println!(
            "{}",
            json!({"status":"delivery_verified","receipt":ack,"bytes":verified.received})
        );
        Ok(())
    }
    fn grant(&self, h: &Signed, request: &Hello) -> io::Result<Grant> {
        self.active(request.expires)?;
        let prefix: Prefix =
            serde_json::from_slice(&required(self.d, &self.source_name("prefix.json"))?)?;
        let shard = self.descriptor();
        prefix.verify(shard)?;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Origin {
            commit: String,
            binary: String,
        }
        let origin: Origin =
            serde_json::from_slice(&required(self.d, &self.source_name("origin.json"))?)?;
        let mut layout = Vec::new();
        let mut layouts = Vec::new();
        for (i, key) in ARTIFACTS.iter().enumerate() {
            let mut source = self
                .d
                .open_file(&self.source_name(key))
                .map_err(io::Error::other)?;
            self.active(request.expires)?;
            let l = StreamLayout::index_preferred(
                &mut source,
                sizes(shard)[i],
                AUTOMATIC_START_PART_BYTES,
            )
            .map_err(io::Error::other)?;
            layouts.push(l.digest().map_err(io::Error::other)?.to_string());
            layout.push(l);
        }
        let issued = now()?;
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce).map_err(|_| invalid())?;
        let previous = self.previous()?;
        let job_until = previous.as_ref().map_or_else(
            || {
                (issued + 5400)
                    .min(request.expires)
                    .min(self.session.expires)
            },
            |(_, g)| g.job_until,
        );
        let same = previous
            .as_ref()
            .map(|(_, g)| g)
            .filter(|old| old.round == self.batch);
        let ttl = if self.leg == 3 { 40 } else { 1800 };
        let deadline = (issued + ttl)
            .min(job_until)
            .min(request.expires)
            .min(self.session.expires);
        check(deadline > issued + 15)?;
        Ok(Grant {
            version: VERSION.into(),
            hello: lab::digest(&encode(h)?),
            issuer: self.registration.local().into(),
            recipient: request.sender.clone(),
            generation: self.session.generation,
            issued,
            deadline,
            leg: self.leg,
            job_until,
            worker_generation: request.session,
            job: same.map_or_else(|| lab::digest(&nonce), |old| old.job.clone()),
            attempt: same.map_or(1, |old| old.attempt + 1),
            round: self.batch,
            shard: (self.registration.slot - 1) as u8,
            contract: contract(shard)?,
            source_commit: origin.commit,
            producer_binary: origin.binary,
            prefix,
            layout: layout.try_into().map_err(|_| invalid())?,
            layouts: layouts.try_into().map_err(|_| invalid())?,
            budget: sizes(shard).iter().sum(),
        })
    }
    fn tracker(
        &self,
        until: u64,
        object: usize,
        index: usize,
    ) -> impl FnMut(&'static str, usize, usize) -> io::Result<()> + '_ {
        let mut last = None::<Instant>;
        move |phase, pos, ack| {
            self.trace.phase(phase);
            self.trace.progress(object, index, pos, ack);
            self.trace.time(until)?;
            if last.is_none_or(|t| t.elapsed() >= Duration::from_millis(150)) {
                self.active(until)?;
                last = Some(Instant::now());
            }
            if ack != 0 {
                self.cut(object, index, ack)?;
            }
            Ok(())
        }
    }
    fn serve(&self, s: &mut Pair, g: &Grant, pin: &str) -> io::Result<([u64; 4], [usize; 4])> {
        let mut bytes_by_object = [0u64; 4];
        let mut reused = g.layout.each_ref().map(|l| l.parts.len());
        self.trace.event("serve");
        let pacer = self
            .shared
            .clone()
            .unwrap_or_else(TrafficController::automatic);
        self.trace.part_high_us.set(self.previous_cost()?);
        let peer = if self.registration.slot == 1 {
            "slot1"
        } else {
            "slot2"
        };
        let mut feedback = window::Feedback::new(&pacer, peer)?;
        let mut durable = self
            .d
            .lock_file(&self.label("barriers.ndjson"))
            .map_err(io::Error::other)?;
        let mut billed = 0u64;
        let mut log = self
            .d
            .lock_file(&self.label("ranges.ndjson"))
            .map_err(io::Error::other)?;
        let mut cursor = 0;
        let mut epoch = None::<String>;
        for (i, l) in g.layout.iter().enumerate() {
            let mut f = self
                .d
                .open_file(&self.source_name(ARTIFACTS[i]))
                .map_err(io::Error::other)?;
            let mut last = None;
            let mut pending: Option<Instant> = None;
            loop {
                self.trace.in_flight.set(None);
                self.trace.phase("pull");
                self.active(g.deadline)?;
                let pull: Pull = recv(s)?;
                self.active(g.deadline)?;
                check(pull.grant == pin && pull.object == i && pull.durable == last)?;
                // The next authenticated pull follows the receiver's durable barrier.
                if let Some(start) = pending.take() {
                    writeln!(
                        durable,
                        "{}",
                        json!({"grant":pin,"object":i,"index":last,"durable_pull_us":start.elapsed().as_micros(),"elapsed_us":self.trace.elapsed()})
                    )?;
                    self.trace.part_high_us.set(
                        self.trace
                            .part_high_us
                            .get()
                            .max(start.elapsed().as_micros().try_into().unwrap_or(u64::MAX)),
                    );
                }
                let Some(index) = pull.index else { break };
                check(index < l.parts.len() && last.is_none_or(|n| index > n))?;
                self.cut(i, index, 0)?;
                // Only negotiate renewal at a requested, still missing boundary.
                // No reset of the job deadline. A lost negotiation fails closed.
                let remaining = l.bytes - index as u64 * AUTOMATIC_START_PART_BYTES
                    + g.layout[i + 1..].iter().map(|l| l.bytes).sum::<u64>();
                let left = g.deadline.saturating_sub(now()?);
                let estimate = remaining.div_ceil(pacer.rate_bytes_s().max(1));
                let at_risk = self.part_at_risk(left, l.parts[index].bytes, pacer.rate_bytes_s());
                if at_risk && !self.registration.recovery {
                    self.trace.phase("insufficient_read_window");
                    return Err(io::ErrorKind::TimedOut.into());
                }
                if self.registration.recovery
                    && (at_risk
                        || (self.leg == 3 && i == 2 && index == 2)
                        || (left <= 25 && estimate + 10 >= left))
                {
                    self.trace.phase("renewal_negotiation");
                    window::Part::new(pin, i, index, l.parts[index].bytes as usize)?.renew(s)?;
                    self.rotate(g, pin, i, index)?;
                    return Err(invalid());
                }
                self.trace.phase("read_part");
                let read = Instant::now();
                pending = Some(read);
                let bytes = l.read_part(&mut f, index).map_err(io::Error::other)?;
                let read_us = read.elapsed().as_micros();
                billed = billed.checked_add(bytes.len() as u64).ok_or_else(invalid)?;
                check(billed <= g.budget)?;
                let started = Instant::now();
                self.trace.progress(i, index, 0, 0);
                let auth_start = self.trace.auth_us();
                let rate = pacer.rate_bytes_s();
                let mut m = window::Metrics::default();
                let transfer = window::Part::new(pin, i, index, bytes.len())?.transmit(
                    s,
                    &bytes,
                    &mut feedback,
                    &mut m,
                    self.leg == 2 && i == 2 && index == 1,
                    self.tracker(g.deadline, i, index),
                );
                let page = pacer.decision_page(epoch.as_deref(), cursor, 512);
                cursor = page["latest"].as_u64().ok_or_else(invalid)?;
                epoch = Some(page["epoch"].as_str().ok_or_else(invalid)?.to_owned());
                let row = json!({"grant":pin,"object":i,"index":index,"requested":bytes.len(),"us":started.elapsed().as_micros(),
 "elapsed_us":self.trace.elapsed(),"initial_rate":rate,"after_rate":pacer.rate_bytes_s(),"read_hash_us":read_us,
 "feedback":page,"window":m.summary(),"remaining_before":remaining,"estimate_s":estimate,"left_s":left,
 "authority_us":self.trace.auth_us()-auth_start});
                if let Err(err) = transfer {
                    self.save("incomplete.json", &row)?;
                    return Err(err);
                }
                self.active(g.deadline)?;
                self.trace.in_flight.set(None);
                self.trace.phase("range_log");
                let mut row = row;
                row["sent"] = json!(bytes.len());
                writeln!(log, "{row}")?;
                bytes_by_object[i] += bytes.len() as u64;
                reused[i] -= 1;
                last = Some(index);
            }
            log.sync_data()?;
            durable.sync_data()?;
        }
        self.save(
            "sent.json",
            &json!({"bytes":billed,"tls":s.traffic(),"automatic":pacer.is_automatic(),"tandem":self.shared.is_some(),"peer":peer,"at":now()?}),
        )?;
        Ok((bytes_by_object, reused))
    }
    fn download(&self, s: &mut Pair, g: &Grant, pin: &str, start: Instant) -> io::Result<Ready> {
        self.trace.event("download");
        let dir = self.d.child("cache", true).map_err(io::Error::other)?;
        let root = self.path.join("cache");
        let store =
            StreamStore::open_staging(&root, self.registration.quota).map_err(io::Error::other)?;
        check(
            Directory::open(&root)
                .map_err(io::Error::other)?
                .identity()
                .map_err(io::Error::other)?
                == dir.identity().map_err(io::Error::other)?,
        )?;
        let mut received = [0; 4];
        let mut reused = [0; 4];
        let mut log = self
            .d
            .lock_file(&self.label("received.ndjson"))
            .map_err(io::Error::other)?;
        let mut manifest = Vec::new();
        for (i, l) in g.layout.iter().enumerate() {
            self.active(g.deadline)?;
            let mut timings = StreamTimings::default();
            let begin = Instant::now();
            let mut pending = None;
            let mut recorded = None;
            let receipt = store
                .receive_profiled(
                    l,
                    |index, part| {
                        let mut fetch = || -> io::Result<Vec<u8>> {
                            self.active(g.deadline)?;
                            // Each next fetch follows a one-part durable ledger barrier.
let durable=pending.take();
if let Some(last) = durable {
                                writeln!(log, "{}", json!({"durable":last,"object":i}))?;
                                log.sync_data()?;
                            }
                            check(part.bytes <= FRAME as u64)?;
                            send(
                                s,
                                &Pull {
                                    grant: pin.into(),
                                    object: i,
index: Some(index),durable,
                                },
                            )?;
                            self.cut(i, index, 0)?;
                            self.trace.progress(i,index,0,0);
                            let mut buf = vec![0; part.bytes as usize];
let mut m=window::Metrics::default();
let result=window::Part::new(pin,i,index,buf.len())?.receive(s,&mut buf,&mut m,self.tracker(g.deadline,i,index));
match result{
 Ok(true)=>{},
 Ok(false) if self.registration.recovery =>{self.active(g.deadline)?;self.rotate(g,pin,i,index)?;return Err(invalid())},
 Ok(false)=>return Err(invalid()),
 Err(err)=>{self.save("incomplete.json",&json!({"grant":pin,"object":i,"index":index,"elapsed_us":self.trace.elapsed(),"window":m.summary()}))?;return Err(err)}
}
                            self.active(g.deadline)?;
                            self.trace.in_flight.set(None);
                            self.trace.phase("store");
writeln!(log,"{}",json!({"object":i,"grant":pin,"received_index":index,"bytes":buf.len(),"data_acks":m.acks,"window":m.summary(),"elapsed_us":self.trace.elapsed()}))?;
                            pending = Some(index);
                            Ok(buf)
                        };
                        fetch().map_err(|e| {
                            recorded = Some(e);
                            kvalah_core::KvalahError::new(
                                kvalah_core::ErrorCode::ChunkRetry,
                                "native transfer interrupted",
                            )
                        })
                    },
                    Some(&mut timings),
                )
                .map_err(|e| recorded.unwrap_or_else(|| io::Error::other(e)))?;
            let durable = pending.take();
            if let Some(last) = durable {
                writeln!(log, "{}", json!({"durable":last,"object":i}))?;
                log.sync_data()?;
            }
            let stored = begin.elapsed().as_micros();
            self.active(g.deadline)?;
            self.trace.phase("verify_object");
            let mut data = store.contents(l).map_err(io::Error::other)?;
            match i {
                1 => {
                    data.read_to_end(&mut manifest)?;
                    check(lab::digest(&manifest) == tail::MANIFEST)?;
                }
                2 => verify_weights(&mut data, &manifest, || self.active(g.deadline))?,
                3 => {
                    let mut raw = Vec::new();
                    data.read_to_end(&mut raw)?;
                    check(
                        raw.len() == activation_bytes(self.descriptor())
                            && lab::digest(&raw) == g.prefix.activation
                            && finite_fp16(&raw),
                    )?;
                }
                _ => {}
            }
            self.active(g.deadline)?;
            received[i] = receipt.wire_bytes;
            reused[i] = receipt.reused;
            self.save(&format!("object-{i}.json"),&json!({"index":i,"receipt":receipt,"timings":timings,
                "stored_us":stored,"verified_us":begin.elapsed().as_micros(),"tls":s.traffic(),"at":now()?}))?;
            send(
                s,
                &Pull {
                    grant: pin.into(),
                    object: i,
                    index: None,
                    durable,
                },
            )?;
        }
        Ok(Ready {
            version: VERSION.into(),
            job: g.job.clone(),
            grant: pin.into(),
            binding: lab::digest(&s.binding()),
            generation: self.session.generation,
            checked: g.layouts.clone(),
            received,
            reused,
            tensors: 50,
            elapsed_us: start
                .elapsed()
                .as_micros()
                .try_into()
                .map_err(|_| invalid())?,
            tls: s.traffic(),
            complete: now()?,
        })
    }
}

fn hex_digest(digest: Sha256) -> String {
    digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn verify_weights(
    f: &mut File,
    manifest: &[u8],
    poll: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    use std::io::{Seek, SeekFrom};
    check(lab::digest(manifest) == tail::MANIFEST && f.metadata()?.len() == WEIGHT_BYTES)?;
    let m: Value = serde_json::from_slice(manifest)?;
    tail::ranges(&m["tensors"], 391570176)?;
    let table = m["checksums"].as_object().ok_or_else(invalid)?;
    check(table.len() == 50)?;
    f.seek(SeekFrom::Start(0))?;
    let mut header = [0; 5680];
    f.read_exact(&mut header)?;
    check(
        header[..8] == 5672u64.to_le_bytes()
            && serde_json::from_slice::<Value>(&header[8..])? == m["tensors"],
    )?;
    let mut buffer = vec![0; 256 << 10];
    for (name, expected) in table {
        let span = &m["tensors"][name]["data_offsets"];
        let begin = span[0].as_u64().ok_or_else(invalid)?;
        let mut left = span[1]
            .as_u64()
            .and_then(|n| n.checked_sub(begin))
            .ok_or_else(invalid)?;
        check(f.stream_position()? == 5680 + begin)?;
        let mut digest = Sha256::new();
        while left > 0 {
            if left % (8 << 20) < buffer.len() as u64 {
                poll()?;
            }
            let n = left.min(buffer.len() as u64) as usize;
            f.read_exact(&mut buffer[..n])?;
            digest.update(&buffer[..n]);
            left -= n as u64;
        }
        check(expected == &hex_digest(digest))?;
    }
    check(f.stream_position()? == WEIGHT_BYTES)
}

fn sign_device<T: Serialize + DeserializeOwned>(
    d: &Directory,
    member: &str,
    client: bool,
    v: &T,
) -> io::Result<Signed> {
    let raw = encode(v)?;
    let key = rustls::pki_types::PrivateKeyDer::try_from(required(d, "key.der")?)
        .map_err(|_| invalid())?;
    let signing =
        rustls::crypto::aws_lc_rs::sign::any_supported_type(&key).map_err(io::Error::other)?;
    let sig = signing
        .choose_scheme(&[rustls::SignatureScheme::ECDSA_NISTP256_SHA256])
        .ok_or_else(invalid)?
        .sign(&preimage(&raw))
        .map_err(io::Error::other)?;
    let signed = Signed {
        leaf: STANDARD.encode(required(d, "leaf.der")?),
        payload: STANDARD.encode(raw),
        signature: STANDARD.encode(sig),
    };
    signed.verify::<T>(member, client)?;
    Ok(signed)
}
