//! Pull-only transfer in an operator-bound Pair session. The source and cache
//! are separate directory capabilities. No file name ever arrives from a peer.
use super::*;
mod supervisor;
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
const VERSION: &str = "kvalah.en.delivery/2";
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
fn now() -> io::Result<u64> {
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
}
impl Registration {
    pub(super) fn scope(&self) -> io::Result<&'static str> {
        check(
            self.endpoint.ip().is_private()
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
        Ok(if self.coordinator {
            if self.recovery {
                "en-resume-serve/2"
            } else {
                "en-serve/2"
            }
        } else {
            self.pull_scope()
        })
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
    Ok(lab::digest(&encode(
        &json!({"model":"Qwen/Qwen2.5-0.5B-Instruct","revision":REV,
     "config":"18e18afcaccafade98daf13a54092927904649e1dd4eba8299ab717d5d94ff45",
     "subset":tail::FILE,"tensors":tail::MANIFEST,"cut":20,"weights":"BF16","input":"little-endian FP16 [8,n,896]",
     "positions":"0..length, right pad, causal, columns length-2 and length-1","supervised":16,
     "dataset":DATASET,"descriptor":DESCRIPTORS[shard],"rights":"exactly four objects, read and verify only, no execution, no offline, no update",
     "quota":CAP,"max_buffer":FRAME,"manifest":"safetensors/1","notice":NOTICE,"license":LICENSE,
     "steps":0,"batch":8,"rank":8,"alpha":16,"optimizer":"disabled","parent":null,
     "replay":"resume verified parts only","validator":"en-bf16/2"}),
    )?))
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
    fn verify(&self, reg: &Registration, h: &Signed, hello: &Hello) -> io::Result<()> {
        let shard = reg.slot - 1 + 2 * usize::from(self.leg == 4);
        self.prefix.verify(shard)?;
        let clock = now()?;
        check(
            self.version == VERSION
                && self.hello == lab::digest(&encode(h)?)
                && self.issuer == reg.members[0]
                && self.recipient == reg.members[reg.slot]
                && self.generation != 0
                && self.issued <= clock.saturating_add(5)
                && self.deadline > clock
                && self.deadline > self.issued
                && self.deadline - self.issued <= 1800
                && self.deadline <= hello.expires
                && hex(&self.job, 64)
                && self.leg == hello.leg
                && if reg.recovery {
                    (1..=4).contains(&self.leg)
                } else {
                    self.leg == 0
                }
                && self.attempt
                    == if (1..=3).contains(&self.leg) {
                        u32::from(self.leg)
                    } else {
                        1
                    }
                && self.round == 0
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

impl Context<'_> {
    fn active(&self, until: u64) -> io::Result<()> {
        let r = &self.registration;
        let s = lab::check(self.path, &self.pin, r.scope()?, false)?;
        check(
            s.generation == self.session.generation
                && s.expires == self.session.expires
                && lab::digest(&required(self.d, "engine02.json")?) == self.pin
                && now()? < until,
        )
    }
    fn sign<T: Serialize + DeserializeOwned>(&self, v: &T) -> io::Result<Signed> {
        let r = &self.registration;
        let raw = encode(v)?;
        let key = rustls::pki_types::PrivateKeyDer::try_from(required(self.d, "key.der")?)
            .map_err(|_| invalid())?;
        let signing =
            rustls::crypto::aws_lc_rs::sign::any_supported_type(&key).map_err(io::Error::other)?;
        let sig = signing
            .choose_scheme(&[rustls::SignatureScheme::ECDSA_NISTP256_SHA256])
            .ok_or_else(invalid)?
            .sign(&preimage(&raw))
            .map_err(io::Error::other)?;
        let signed = Signed {
            leaf: STANDARD.encode(required(self.d, "leaf.der")?),
            payload: STANDARD.encode(raw),
            signature: STANDARD.encode(sig),
        };
        signed.verify::<T>(r.local(), !r.coordinator)?;
        Ok(signed)
    }
    fn save<T: Serialize>(&self, name: &str, v: &T) -> io::Result<()> {
        self.d
            .create(&self.label(name), &encode(v)?)
            .map_err(io::Error::other)
    }
    pub(super) fn run(mut self, mode: &OsStr) -> io::Result<()> {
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
            let mut weights = self.d.open_file(ARTIFACTS[2]).map_err(io::Error::other)?;
            verify_weights(&mut weights, &required(self.d, ARTIFACTS[1])?, || {
                self.active(self.session.expires)
            })?;
            for (i, name) in ARTIFACTS.iter().enumerate() {
                let mut file = self.d.open_file(name).map_err(io::Error::other)?;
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
        self.save("opening.json",&json!({"at":now()?,"binary":runtime,"pid":std::process::id(),
            "before": self.d.entries_bounded(96).map_err(io::Error::other)?.iter().map(|(k,_)|k).collect::<Vec<_>>()}))?;
        let mut socket = Pair::open_guarded(
            r.endpoint,
            r.coordinator.then_some(r.worker),
            false,
            leaf,
            required(self.d, "key.der")?,
            r.peer(),
            || self.active(self.session.expires),
        )?;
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
                && request.binding == binding
                && request.sender == r.members[r.slot]
                && request.receiver == r.members[0]
                && request.expires > now()?
                && request.session != 0
                && request.scope == r.pull_scope()
                && request.leg == self.leg
                && request.previous == self.previous()?.map(|(pin, _)| pin)
                && request.free >= CAP
                && request.quota >= CAP
                && request.runtime == r.runtime,
        )?;
        self.save("request.json", &hello)?;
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
        self.check_continuity(&grant)?;
        self.save("grant.json", &signed)?;
        let pin = lab::digest(&encode(&signed)?);
        let mut sent = None;
        let receipt: Signed = if r.coordinator {
            send(&mut socket, &signed)?;
            sent = Some(self.serve(&mut socket, &grant, &pin)?);
            recv(&mut socket)?
        } else {
            let ready = self.download(&mut socket, &grant, &pin, start)?;
            self.sign(&ready)?
        };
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
                && verified
                    .received
                    .iter()
                    .zip(sizes(self.descriptor()))
                    .all(|(&n, max)| n <= max),
        )?;
        self.active(grant.deadline)?;
        self.save("delivered.json", &receipt)?;
        let ack = lab::digest(&encode(&receipt)?);
        if r.coordinator {
            send(&mut socket, &ack)?;
        } else {
            send(&mut socket, &receipt)?;
            check(recv::<String>(&mut socket)? == ack)?;
        }
        self.save("finished.json",&json!({"elapsed_us":start.elapsed().as_micros(),"tls":socket.traffic(),"receipt":ack,"at":now()?}))?;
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
        let deadline = (issued + 1800)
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
            job: if matches!(self.leg, 2 | 3) {
                self.previous()?.ok_or_else(invalid)?.1.job
            } else {
                lab::digest(&nonce)
            },
            attempt: if (1..=3).contains(&self.leg) {
                u32::from(self.leg)
            } else {
                1
            },
            round: 0,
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
    fn serve(&self, s: &mut Pair, g: &Grant, pin: &str) -> io::Result<([u64; 4], [usize; 4])> {
        let mut bytes_by_object = [0u64; 4];
        let mut reused = g.layout.each_ref().map(|l| l.parts.len());
        let pacer = TrafficController::automatic();
        let runtime = tokio::runtime::Handle::current();
        let mut billed = 0u64;
        let mut log = self
            .d
            .lock_file(&self.label("ranges.ndjson"))
            .map_err(io::Error::other)?;
        let mut report = Instant::now();
        let mut delivered = 0u64;
        for (i, l) in g.layout.iter().enumerate() {
            let mut f = self
                .d
                .open_file(&self.source_name(ARTIFACTS[i]))
                .map_err(io::Error::other)?;
            let mut last = None;
            loop {
                self.active(g.deadline)?;
                let pull: Pull = recv(s)?;
                self.active(g.deadline)?;
                check(pull.grant == pin && pull.object == i)?;
                let Some(index) = pull.index else { break };
                check(index < l.parts.len() && last.is_none_or(|n| index > n))?;
                self.cut(i, index, 0)?;
                let bytes = l.read_part(&mut f, index).map_err(io::Error::other)?;
                billed = billed.checked_add(bytes.len() as u64).ok_or_else(invalid)?;
                check(billed <= g.budget)?;
                let started = Instant::now();
                let mut offset = 0;
                let rate = pacer.rate_bytes_s();
                while offset < bytes.len() {
                    self.active(g.deadline)?;
                    let n = (pacer.rate_bytes_s() / 5).clamp(4096, 128 << 10) as usize;
                    let end = (offset + n).min(bytes.len());
                    s.write_all(&((end - offset) as u32).to_be_bytes())?;
                    while offset < end {
                        let n = tokio::task::block_in_place(|| {
                            runtime.block_on(s.data_frame(&pacer, &bytes[offset..end]))
                        })?;
                        offset += n;
                        delivered += n as u64;
                    }
                    s.flush()?;
                    let ping = Instant::now();
                    let mut probe = [0];
                    s.read_exact(&mut probe)?;
                    check(probe == [1])?;
                    self.cut(i, index, offset)?;
                    pacer.observe_control(ping.elapsed());
                    if report.elapsed() >= Duration::from_millis(250) {
                        pacer.observe_delivery(delivered, report.elapsed());
                        delivered = 0;
                        report = Instant::now();
                    }
                }
                writeln!(
                    log,
                    "{}",
                    json!({"object":i,"index":index,"sent":bytes.len(),"us":started.elapsed().as_micros(),"initial_rate":rate,"after_rate":pacer.rate_bytes_s()})
                )?;
                bytes_by_object[i] += bytes.len() as u64;
                reused[i] -= 1;
                last = Some(index);
            }
            log.sync_data()?;
        }
        self.save(
            "sent.json",
            &json!({"bytes":billed,"tls":s.traffic(),"automatic":pacer.is_automatic(),"at":now()?}),
        )?;
        Ok((bytes_by_object, reused))
    }
    fn download(&self, s: &mut Pair, g: &Grant, pin: &str, start: Instant) -> io::Result<Ready> {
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
                            if let Some(last) = pending.take() {
                                writeln!(log, "{}", json!({"durable":last,"object":i}))?;
                                log.sync_data()?;
                            }
                            check(part.bytes <= FRAME as u64)?;
                            send(
                                s,
                                &Pull {
                                    grant: pin.into(),
                                    object: i,
                                    index: Some(index),
                                },
                            )?;
                            self.cut(i, index, 0)?;
                            let mut buf = vec![0; part.bytes as usize];
                            let mut offset = 0;
                            while offset < buf.len() {
                                self.active(g.deadline)?;
                                let mut len = [0; 4];
                                s.read_exact(&mut len)?;
                                let n = u32::from_be_bytes(len) as usize;
                                check((1..=128 << 10).contains(&n) && n <= buf.len() - offset)?;
                                s.read_exact(&mut buf[offset..offset + n])?;
                                s.write_all(&[1])?;
                                s.flush()?;
                                offset += n;
                                self.cut(i, index, offset)?;
                            }
                            self.active(g.deadline)?;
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
            if let Some(last) = pending.take() {
                writeln!(log, "{}", json!({"durable":last,"object":i}))?;
                log.sync_data()?;
            }
            let stored = begin.elapsed().as_micros();
            self.active(g.deadline)?;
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
