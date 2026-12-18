//! A second, independently enrolled profile is necessary even to request
//! the one-step quarantine assignment. A Ready is evidence, never authority.
use super::*;
mod preparation;
pub(in super::super) mod quarantine;
const REQUEST: &str = "kvalah.en.step-request/1";
const ONE: &str = "kvalah.en.step/1";
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct Policy {
    delivery: PathBuf,
    delivery_config: String,
    issuer: bool,
    leg: u8,
    slot: usize,
    local_binary: String,
    coordinator_binary: String,
    #[serde(default)]
    executor: Option<quarantine::Spec>,
    #[serde(default)]
    reference: Option<quarantine::review::Reference>,
    // The recipient allows one contribution, without a pre-positioned job.
    #[serde(default)]
    contribute: bool,
    // Only the issuer knows the digest of the enrolled three-party plan.
    cohort: Option<String>,
}
impl Policy {
    pub(in super::super) fn identity(&self, d: &Directory) -> io::Result<()> {
        self.scope()?;
        let source = Directory::open(&self.delivery).map_err(io::Error::other)?;
        let raw = required(&source, "engine02.json")?;
        check(self.delivery_config == lab::digest(&raw))?;
        let Profile::Delivery { registration } = serde_json::from_slice(&raw)? else {
            return Err(invalid());
        };
        registration.local_identity(d)?;
        registration.local_identity(&source)?;
        check(registration.slot == self.slot && registration.coordinator == self.issuer)?;
        lab::check(
            &self.delivery,
            &self.delivery_config,
            registration.scope()?,
            false,
        )?;
        Ok(())
    }
    pub(in super::super) fn scope(&self) -> io::Result<&'static str> {
        check(
            self.delivery.is_absolute()
                && self.leg <= supervisor::MAX_LEGS
                && (1..=2).contains(&self.slot)
                && hex(&self.delivery_config, 64)
                && hex(&self.local_binary, 64)
                && hex(&self.coordinator_binary, 64)
                && (!self.issuer
                    || (cfg!(windows) && self.local_binary == self.coordinator_binary)),
        )?;
        check(!self.contribute || (!self.issuer && self.executor.is_some()))?;
        check(
            self.cohort
                .as_ref()
                .is_none_or(|id| self.issuer && self.reference.is_some() && hex(id, 64)),
        )?;
        if let Some(reference) = &self.reference {
            check(self.issuer && self.executor.is_none())?;
            reference.validate()?;
            return Ok(if self.cohort.is_some() {
                "en-a0-issue/1"
            } else {
                "en-step-audit/1"
            });
        }
        if let Some(spec) = &self.executor {
            check(!self.issuer)?;
            spec.validate()?;
            return Ok(if self.contribute {
                "en-a0-worker/1"
            } else {
                "en-step-isolated/1"
            });
        }
        Ok(if self.issuer {
            "en-step-issue/1"
        } else {
            "en-step-quarantine/1"
        })
    }
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: String,
    receipt: String,
    binding: String,
    generation: u64,
    expires: u64,
    profile: String,
    domain: String,
    member: String,
    runtime: String,
    nonce: String,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct One {
    version: String,
    request: String,
    grant: String,
    receipt: String,
    generation: u64,
    issuer_domain: String,
    issuer_profile: String,
    issued: u64,
    expires: u64,
    nonce: String,
    terms: Value,
}
fn nonce() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| invalid())?;
    Ok(lab::digest(&bytes))
}
fn binary() -> io::Result<String> {
    let mut src = File::open(std::env::current_exe()?)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 128 << 10];
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hex_digest(hash))
}
fn terms(r: &Registration, g: &Grant, policy: &Policy) -> Value {
    let i = r.slot - 1;
    let initial = lab::digest(&vec![0; 4 * 896 * 8 * 4]);
    let inputs = json!({"revision":REV,"model":SOURCE,"tokenizer":TOKENIZER,"boundary":20,
 "subset":tail::FILE,"tensors":tail::MANIFEST,"weights_dtype":"BF16","input_dtype":"FP16-LE",
 "layouts":g.layouts,"input":g.prefix.activation,"shape":[8,WIDTHS[i],896],
 "train":DATASET,"descriptor":DESCRIPTORS[i],"mask":g.prefix.packet.masks,"targets":16});
    let optimizer = json!({"parent":initial,"adam":{"m":initial,"v":initial,"reset":true,"lr":0.004,"clip":1.0,
 "beta":[0.9,0.999],"epsilon":1e-8,"reduction":"mean-supervised","parameter":"self_attn.o_proj.B",
 "layers":[20,21,22,23],"rank":8,"alpha":16,"A":"66cd019f9ecc5b8ccbbc5f1d14a1b772351bb495dfa7275a6aa4c0af7c9f67e9"}});
    json!({
    "purpose":"one-quarantined-update","apply":false,"role":"train",
    "coordinator":r.members[0],"participant":r.members[r.slot],"membership":r.members,
    "slot":r.slot,"backend":if r.slot==1{"CUDA"}else{"MLX"},
    "coordinator_binary":policy.coordinator_binary,"runtime":r.runtime,
    "job":g.job,"shard":i,"round":0,"step":1,"count":1,"seed":39017,
    "inputs":inputs,"optimizer":optimizer,"limits":{"offline_s":30,"cpu_pct_max":25,"gpu_pct_max":25,"stop_s":20,"max_day_s":86400,
    "policy":"local-stricter-only","admission":"isolated, verified, fresh permit required"}
    })
}
const A0_REQUEST: &str = "kvalah.en.a0-request/1";
const A0_ONE: &str = "kvalah.en.a0-candidate/1";
fn offer(r: &Registration, g: &Grant, policy: &Policy, cohort: Option<&str>) -> io::Result<Value> {
    let mut value = terms(r, g, policy);
    if let Some(id) = cohort {
        check(hex(id, 64))?;
        value["purpose"] = json!("one-contribution-a0");
        value["cohort"] = json!(id);
        value["weight"] = json!([16, 48]);
    }
    Ok(value)
}

struct Bound<'a> {
    config: &'a Policy,
    path: &'a Path,
    d: &'a Directory,
    pin: String,
    session: lab::Session,
    domain: String,
}
impl Bound<'_> {
    fn check(&self) -> io::Result<()> {
        let state = lab::check(self.path, &self.pin, self.config.scope()?, false)?;
        check(
            state.generation == self.session.generation
                && state.expires == self.session.expires
                && self.pin == lab::digest(&required(self.d, "engine02.json")?)
                && self.domain == lab::digest(&required(self.d, "host-binding-v1.json")?),
        )
    }
}
fn saved(ctx: &Context<'_>, name: &str) -> io::Result<Signed> {
    let bytes = ctx
        .d
        .read(&ctx.label(name), FRAME as u64)
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    let s: Signed = serde_json::from_slice(&bytes)?;
    check(encode(&s)? == bytes)?;
    Ok(s)
}
fn package(ctx: &Context<'_>, qa: &Bound<'_>) -> io::Result<(Grant, String, String)> {
    let r = &ctx.registration;
    let worker = &r.members[r.slot];
    let issuer = &r.members[0];
    let signed = saved(ctx, "grant.json")?;
    let g: Grant = signed.verify(issuer, false)?;
    let pin = lab::digest(&encode(&signed)?);
    let req = saved(ctx, "request.json")?;
    let h: Hello = req.verify(worker, true)?;
    let delivered = saved(ctx, "delivered.json")?;
    let ready: Ready = delivered.verify(worker, true)?;
    let receipt = lab::digest(&encode(&delivered)?);
    let done: Value = serde_json::from_slice(&required(ctx.d, &ctx.label("finished.json"))?)?;
    check(
        g.round == 0
            && g.leg == ctx.leg
            && g.worker_generation != 0
            && (!r.coordinator || g.generation == ctx.session.generation)
            && (r.coordinator || g.worker_generation == ctx.session.generation)
            && h.framing.as_deref() == Some(window::VERSION)
            && h.sender == *worker
            && h.receiver == *issuer
            && h.free >= CAP
            && h.quota == r.quota
            && h.version == VERSION
            && h.runtime == r.runtime
            && h.scope == r.pull_scope()
            && ready.version == VERSION
            && ready.job == g.job
            && ready.grant == pin
            && ready.binding == h.binding
            && ready.checked == g.layouts
            && ready.valid_amounts(&g)
            && ready.tensors == 50
            && ready.generation == h.session
            && ready.complete >= g.issued.saturating_sub(5)
            && ready.complete < g.deadline
            && done["job"] == g.job
            && done["receipt"] == receipt
            && done["batch"] == 0
            && g.job_until > now()?.saturating_add(5),
    )?;
    // Validate historical issuance at its own time. Read consent is not
    // extended, and a distinct live enrollment is checked for the new request.
    g.prefix.verify(r.slot - 1)?;
    g.validate_at(r, &req, &h, r.slot - 1, g.issued)?;
    let store = if r.coordinator {
        None
    } else {
        let dir = ctx.d.child("cache", false).map_err(io::Error::other)?;
        let path = ctx.path.join("cache");
        check(
            Directory::open(&path)
                .map_err(io::Error::other)?
                .identity()
                .map_err(io::Error::other)?
                == dir.identity().map_err(io::Error::other)?,
        )?;
        Some(StreamStore::open_staging(&path, r.quota).map_err(io::Error::other)?)
    };
    let mut manifest = Vec::new();
    for (i, l) in g.layout.iter().enumerate() {
        qa.check()?;
        ctx.active(ctx.session.expires)?;
        let mut file = if let Some(store) = &store {
            store.contents(l).map_err(io::Error::other)?
        } else {
            ctx.d.open_file(ARTIFACTS[i]).map_err(io::Error::other)?
        };
        check(file.metadata()?.len() == l.bytes)?;
        let mut digest = Sha256::new();
        for index in 0..l.parts.len() {
            if index % 16 == 0 {
                qa.check()?;
                ctx.active(ctx.session.expires)?;
            }
            let bytes = l.read_part(&mut file, index).map_err(io::Error::other)?;
            if i == 1 {
                manifest.extend_from_slice(&bytes)
            }
            if i == 3 {
                check(finite_fp16(&bytes))?;
            }
            digest.update(&bytes);
        }
        check(hex_digest(digest) == l.sha256.to_string())?;
        if i == 2 {
            std::io::Seek::rewind(&mut file)?;
            verify_weights(&mut file, &manifest, || {
                qa.check()?;
                ctx.active(ctx.session.expires)
            })?;
        }
    }
    Ok((g, pin, receipt))
}

impl Policy {
    pub(in super::super) fn run(
        &self,
        path: &Path,
        d: &Directory,
        pin: String,
        session: lab::Session,
        mode: &OsStr,
    ) -> io::Result<()> {
        let inspect = mode == "--engine-inspect";
        check(
            inspect
                || if self.issuer {
                    mode == "--engine-deliver"
                } else {
                    mode == "--engine-worker"
                },
        )?;
        let qa = Bound {
            config: self,
            path,
            d,
            pin,
            session,
            domain: lab::digest(&required(d, "host-binding-v1.json")?),
        };
        qa.check()?;
        let cache = Directory::open(&self.delivery).map_err(io::Error::other)?;
        let original = required(&cache, "engine02.json")?;
        check(
            self.delivery_config == lab::digest(&original)
                && cache.identity().map_err(io::Error::other)?
                    != d.identity().map_err(io::Error::other)?
                && cache
                    .read("pair.json", 16384)
                    .map_err(io::Error::other)?
                    .is_none(),
        )?;
        let Profile::Delivery { registration } = serde_json::from_slice(&original)? else {
            return Err(invalid());
        };
        let prior = lab::check(
            &self.delivery,
            &self.delivery_config,
            registration.scope()?,
            false,
        )?;
        check(
            registration.slot == self.slot
                && registration.coordinator == self.issuer
                && registration.local() == lab::digest(&required(d, "leaf.der")?)
                && registration.local() == lab::digest(&required(&cache, "leaf.der")?)
                && self.local_binary == binary()?
                && (self.issuer || registration.runtime == self.local_binary)
                && registration.recovery == (self.leg != 0),
        )?;
        let ctx = Context {
            path: &self.delivery,
            d: &cache,
            pin: self.delivery_config.clone(),
            session: prior,
            registration,
            leg: self.leg,
            batch: 0,
            trace: Trace::new()?,
            shared: None,
        };
        let r = &ctx.registration;
        let _lock = cache.lock_file("delivery.lock").map_err(io::Error::other)?;
        _lock.try_lock().map_err(io::Error::other)?;
        let (g, grant, receipt) = package(&ctx, &qa)?;
        if let Some(reference) = &self.reference {
            reference.local(self.slot - 1, &self.local_binary)?;
        }
        if inspect {
            println!(
                "{}",
                json!({"state":"verified_package","gpu_requested":false})
            );
            return Ok(());
        }
        // A reservation survives crashes, even before a response. Reopening
        // with a new profile cannot mint two assignments for the same receipt.
        qa.check()?;
        let anchor = Instant::now();
        let wall = now()?;
        let mut socket = ctx.connect_checked(|| qa.check())?;
        let binding = lab::digest(&socket.binding());
        let active = || {
            qa.check()?;
            ctx.active(ctx.session.expires)?;
            check(
                wall.saturating_add(anchor.elapsed().as_secs())
                    .abs_diff(now()?)
                    <= 2,
            )
        };
        active()?;
        let review = self.reference.is_some() || self.executor.is_some();
        let a0 = self.contribute || self.cohort.is_some();
        let request_version = if a0 {
            A0_REQUEST
        } else if review {
            "kvalah.en.step-request/3"
        } else {
            REQUEST
        };
        let version = if a0 {
            A0_ONE
        } else if review {
            "kvalah.en.step/3"
        } else {
            ONE
        };
        let request: Signed = if self.issuer {
            recv(&mut socket)?
        } else {
            let q = ctx.sign(&Request {
                version: request_version.into(),
                binding: binding.clone(),
                receipt: receipt.clone(),
                generation: qa.session.generation,
                expires: qa.session.expires,
                domain: qa.domain.clone(),
                profile: qa.pin.clone(),
                runtime: r.runtime.clone(),
                member: r.local().into(),
                nonce: nonce()?,
            })?;
            send(&mut socket, &q)?;
            q
        };
        let q: Request = request.verify(&r.members[r.slot], true)?;
        check(
            q.version == request_version
                && q.member == r.members[r.slot]
                && q.generation > 0
                && q.receipt == receipt
                && q.binding == binding
                && q.runtime == r.runtime
                && hex(&q.profile, 64)
                && hex(&q.domain, 64)
                && hex(&q.nonce, 64)
                && q.expires > now()?
                && (self.issuer
                    || (q.generation == qa.session.generation
                        && q.profile == qa.pin
                        && q.domain == qa.domain
                        && q.expires == qa.session.expires)),
        )?;
        let digest = lab::digest(&encode(&request)?);
        active()?;
        let assignment: Signed = if self.issuer {
            let issued = now()?;
            let expires = (issued + 120)
                .min(q.expires)
                .min(qa.session.expires)
                .min(g.job_until)
                .min(ctx.session.expires);
            check(expires > issued + 55)?;
            ctx.sign(&One {
                version: version.into(),
                request: digest.clone(),
                grant: grant.clone(),
                receipt: receipt.clone(),
                generation: qa.session.generation,
                issuer_profile: qa.pin.clone(),
                issuer_domain: qa.domain.clone(),
                issued,
                expires,
                nonce: nonce()?,
                terms: offer(r, &g, self, self.cohort.as_deref())?,
            })?
        } else {
            recv(&mut socket)?
        };
        let a: One = assignment.verify(&r.members[0], false)?;
        active()?;
        let cohort = if self.contribute {
            Some(a.terms["cohort"].as_str().ok_or_else(invalid)?)
        } else {
            self.cohort.as_deref()
        };
        let ttl = a.expires.checked_sub(a.issued).ok_or_else(invalid)?;
        check(
            a.version == version
                && a.request == digest
                && a.receipt == receipt
                && a.grant == grant
                && a.generation > 0
                && hex(&a.issuer_profile, 64)
                && hex(&a.issuer_domain, 64)
                && hex(&a.nonce, 64)
                && (!self.issuer
                    || (a.issuer_profile == qa.pin
                        && a.generation == qa.session.generation
                        && a.issuer_domain == qa.domain))
                && a.issued <= now()?.saturating_add(5)
                && (56..=120).contains(&ttl)
                && a.expires <= q.expires
                && a.expires <= qa.session.expires
                && a.expires <= g.job_until
                && a.expires <= ctx.session.expires
                && a.expires > now()?.saturating_add(55)
                && anchor.elapsed() < Duration::from_secs(ttl - 55)
                && a.terms == offer(r, &g, self, cohort)?,
        )?;
        let code = lab::digest(&encode(&assignment)?);
        let id = format!("step-{receipt}.json");
        active()?;
        cache
            .create(&id, code.as_bytes())
            .map_err(io::Error::other)?;
        d.create("requested.json", &encode(&request)?)
            .map_err(io::Error::other)?;
        d.create("assigned.json", &encode(&assignment)?)
            .map_err(io::Error::other)?;
        active()?;
        if self.issuer {
            send(&mut socket, &assignment)?;
            check(recv::<String>(&mut socket)? == code)?;
        } else {
            send(&mut socket, &code)?;
        }
        active()?;
        if review {
            check(a.terms["apply"] == false && a.terms["count"] == 1)?;
            let guard = || {
                active()?;
                check(
                    now()?.saturating_add(50) < a.expires
                        && anchor.elapsed() < Duration::from_secs(ttl - 50),
                )
            };
            let channel = preparation::Channel::new(socket, &code, &guard);
            let offline = if let Some(spec) = &self.executor {
                check(!self.issuer)?;
                channel.wait_for_issue(&a, d)?;
                quarantine::remote(&qa, &ctx, g, a.expires, spec, channel)?
            } else {
                check(self.issuer)?;
                channel.await_worker()?
            };
            return quarantine::review::exchange(&qa, &ctx, &q, &a, &code, offline);
        }
        drop(socket);
        // Earlier enrollments never acquire execution rights retroactively.
        d.create(
            "pending.json",
            &encode(
                &json!({"assignment":code,"state":"awaiting_isolated_executor",
 "gpu_requested":false,"applied":false,"at":now()?}),
            )?,
        )
        .map_err(io::Error::other)?;
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "no admitted isolated GPU executor",
        ))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "lab-engine")]
    #[test]
    #[ignore = "requires private signed delivery records"]
    fn real_read_right_is_never_an_update() {
        let path = PathBuf::from(std::env::var_os("KVALAH_ENGINE02_RECOVERY_RECORDS").unwrap());
        let d = Directory::open(&path).unwrap();
        let Profile::Delivery { registration } =
            serde_json::from_slice(&required(&d, "engine02.json").unwrap()).unwrap()
        else {
            panic!()
        };
        let envelope: Signed =
            serde_json::from_slice(&d.read("leg-1-grant.json", FRAME as u64).unwrap().unwrap())
                .unwrap();
        let g: Grant = envelope.verify(registration.local(), false).unwrap();
        assert_eq!(g.contract, contract(0).unwrap());
        assert!(envelope.verify::<One>(registration.local(), false).is_err());
        let req: Signed =
            serde_json::from_slice(&d.read("leg-1-request.json", FRAME as u64).unwrap().unwrap())
                .unwrap();
        let h: Hello = req.verify(registration.peer(), true).unwrap();
        assert!(h.framing.is_none());
        assert!(req.verify::<Request>(registration.peer(), true).is_err());
        let tmp = tempfile::tempdir().unwrap();
        let clean = Directory::open(tmp.path()).unwrap();
        assert!(registration.local_identity(&clean).is_err());
        let digest = lab::digest(&encode(&envelope).unwrap());
        let name = format!("step-{digest}.json");
        clean.create(&name, digest.as_bytes()).unwrap();
        drop(clean);
        let reopened = Directory::open(tmp.path()).unwrap();
        assert!(reopened.create(&name, digest.as_bytes()).is_err());
    }
    #[test]
    fn no_delivery_is_a_step_or_vice_versa() {
        for v in [
            json!({"version":VERSION,"steps":0,"parent":null,"optimizer":"disabled"}),
            json!({"operation":"en-delivery/2","steps":1,"optimizer":"adam-v1"}),
            json!({"operation":"en-step/1","policy":{"issuer":true,"slot":1}}),
        ] {
            assert!(serde_json::from_value::<One>(v.clone()).is_err());
            assert!(serde_json::from_value::<Request>(v.clone()).is_err());
            assert!(serde_json::from_value::<Profile>(v).is_err());
        }
        for shard in 0..6 {
            let desc = read_terms(shard);
            assert_eq!(desc["steps"], 0);
            assert_eq!(desc["parent"], Value::Null);
            assert_eq!(desc["optimizer"], "disabled");
            assert_eq!(
                contract(shard).unwrap(),
                lab::digest(&encode(&desc).unwrap())
            );
        }
    }
}
