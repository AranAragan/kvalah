//! Device-local quarantine. The separate lab consent, short-lived assignment,
//! one-use activation and fresh physical permit are all required.
use super::*;
use kvalah_coordinator::paired::engine01::adam::{Adam, BYTES, bytes};
use std::io::Seek;
#[cfg(any(test, target_os = "macos"))]
mod metal_cache;
pub(in super::super::super) mod review;
mod runtime;

const A: &str = "66cd019f9ecc5b8ccbbc5f1d14a1b772351bb495dfa7275a6aa4c0af7c9f67e9";
const EN: [&str; 3] = [
    "4d6222dc9721a493ca0f518325b3bae453207878e5655dc7950d137e14eaf73e",
    "17095a6efda4b54b84e88cd3bba37d311f5f04c8df9c9984958558eb4cbfc9a5",
    "d54720079badf463397f248330fe8ab59dfafc40362dece9be047514898f3126",
];

fn packet_index(shard: usize, remote: bool) -> io::Result<usize> {
    check(shard < 2 || (shard == 2 && !remote))?;
    prefix_index(shard, 0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super::super) struct Control {
    source: PathBuf,
    subset: PathBuf,
    shard: usize,
    binary: String,
    executor: Spec,
    cohort: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super::super) struct Spec {
    python: PathBuf,
    rx: PathBuf,
    uuid: String,
    excluded: [PathBuf; 3],
    runtime_digest: String,
    container: Option<String>,
    sid_hash: Option<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ticket {
    version: String,
    device: String,
    scope: String,
    profile: String,
    generation: u64,
    consumed_by: String,
    assignment: String,
    executor: String,
    input: Prefix,
    shard: usize,
    issued: u64,
    expires: u64,
    window_ms: u64,
    steps: u8,
    apply: bool,
}
fn fresh(d: &Directory, name: &str, v: &impl Serialize) -> io::Result<()> {
    d.create(name, &serde_json::to_vec(v)?)
        .map_err(io::Error::other)
}

impl Control {
    pub(in super::super::super) fn scope(&self) -> io::Result<&'static str> {
        check(
            cfg!(windows)
                && self.source.is_absolute()
                && self.subset.is_absolute()
                && self.shard <= 2
                && self
                    .cohort
                    .as_ref()
                    .is_none_or(|id| self.shard == 2 && hex(id, 64))
                && hex(&self.binary, 64),
        )?;
        self.executor.validate()?;
        Ok(if self.cohort.is_some() {
            "en-a0-local/1"
        } else {
            "en-step-control/1"
        })
    }
    pub(in super::super::super) fn run(
        &self,
        path: &Path,
        d: &Directory,
        pin: String,
        session: lab::Session,
        mode: &OsStr,
    ) -> io::Result<()> {
        check(mode == "--engine-worker" && self.binary == binary()?)?;
        let source = Directory::open(&self.source).map_err(io::Error::other)?;
        let subset = Directory::open(&self.subset).map_err(io::Error::other)?;
        let input: Prefix = serde_json::from_slice(&required(&source, "prefix.json")?)?;
        let index = packet_index(self.shard, false)?;
        input.verify(index)?;
        check(input.activation == EN[self.shard])?;
        let state = JobState {
            path,
            d,
            keys: d,
            pin,
            session,
            scope: self.scope()?,
            spec: &self.executor,
            remote: false,
        };
        let files = [
            subset.open_file(ARTIFACTS[1]).map_err(io::Error::other)?,
            subset.open_file(ARTIFACTS[2]).map_err(io::Error::other)?,
            source.open_file(ARTIFACTS[3]).map_err(io::Error::other)?,
        ];
        let now = now()?;
        let mut body = json!({"version":"kvalah.en.control/1","nonce":nonce()?,"scope":state.scope,
            "issued":now,"expires":(now+120).min(state.session.expires),"profile":state.pin,"generation":state.session.generation,
            "runtime":self.binary,"revision":REV,"data":DATASET,"descriptor":DESCRIPTORS[index],
            "input":input.activation,"parent":lab::digest(&vec![0;BYTES]),"A":A,"weights":tail::FILE,
            "optimizer":"adam-v1","steps":1,"apply":false});
        if let Some(id) = &self.cohort {
            body["version"] = json!("kvalah.en.a0-local/1");
            body["cohort"] = json!(id);
            body["weight"] = json!([16, 48]);
        }
        let signed = sign_device(d, &state.identity()?, false, &body)?;
        state.live()?;
        fresh(d, "assigned.json", &signed)?;
        state
            .dispatch(input, self.shard, files, now + 120, None)
            .map(|_| ())
    }
}
pub(super) fn remote(
    qa: &Bound<'_>,
    ctx: &Context<'_>,
    g: Grant,
    deadline: u64,
    spec: &Spec,
    channel: preparation::Channel<'_>,
) -> io::Result<Instant> {
    qa.check()?;
    check(!qa.config.issuer && ctx.registration.slot == qa.config.slot)?;
    let store = StreamStore::open_staging(&ctx.path.join("cache"), ctx.registration.quota)
        .map_err(io::Error::other)?;
    let artifact = |i: usize| store.contents(&g.layout[i]).map_err(io::Error::other);
    let files = [artifact(1)?, artifact(2)?, artifact(3)?];
    let state = JobState {
        path: qa.path,
        d: qa.d,
        keys: ctx.d,
        pin: qa.pin.clone(),
        session: lab::check(qa.path, &qa.pin, qa.config.scope()?, false)?,
        scope: qa.config.scope()?,
        spec,
        remote: true,
    };
    check(state.session.generation == qa.session.generation)?;
    state.dispatch(g.prefix, qa.config.slot - 1, files, deadline, Some(channel))
}

struct JobState<'a> {
    path: &'a Path,
    d: &'a Directory,
    keys: &'a Directory,
    pin: String,
    session: lab::Session,
    scope: &'static str,
    spec: &'a Spec,
    remote: bool,
}
impl JobState<'_> {
    fn identity(&self) -> io::Result<String> {
        Ok(lab::digest(&required(self.d, "leaf.der")?))
    }
    fn live(&self) -> io::Result<()> {
        let session = lab::check(self.path, &self.pin, self.scope, false)?;
        check(
            self.pin == lab::digest(&required(self.d, "engine02.json")?)
                && self.session.generation == session.generation
                && self.session.expires == session.expires,
        )
    }
    fn dispatch(
        &self,
        input: Prefix,
        shard: usize,
        mut files: [File; 3],
        deadline: u64,
        channel: Option<preparation::Channel<'_>>,
    ) -> io::Result<Instant> {
        check(channel.is_some() == self.remote)?;
        let anchor = Instant::now();
        let lock = self.d.lock_file("pair.lock").map_err(io::Error::other)?;
        lock.try_lock().map_err(io::Error::other)?;
        let expiry = deadline.min(self.session.expires);
        self.live()?;
        let start = now()?;
        let index = packet_index(shard, self.remote)?;
        check(expiry > start + 55 && expiry <= start + 120 && input.activation == EN[shard])?;
        let poll = || {
            self.live()?;
            if let Some(link) = &channel {
                link.tick(false)?;
            }
            check(
                now()? >= start
                    && now()? + 50 < expiry
                    && anchor.elapsed().as_secs() + 50 < expiry - start,
            )
        };
        input.verify(index)?;
        self.spec
            .verify(&poll)
            .map_err(|e| io::Error::other(format!("runtime preflight: {e}")))?;
        let runtime_us = anchor.elapsed().as_micros();
        let manifest = checked_read(&mut files[0], 11238, tail::MANIFEST)?;
        verify_weights(&mut files[1], &manifest, poll)?;
        let data = checked_read(&mut files[2], activation_bytes(index), &input.activation)?;
        check(finite_fp16(&data))?;
        poll()?;
        let verified_us = anchor.elapsed().as_micros();
        let permit = nonce()?;
        let mut task = Ticket {
            version: "kvalah.en.dispatch/1".into(),
            device: self.identity()?,
            scope: self.scope.into(),
            profile: self.pin.clone(),
            generation: self.session.generation,
            consumed_by: lab::digest(permit.as_bytes()),
            assignment: lab::digest(&required(self.d, "assigned.json")?),
            executor: self.spec.runtime_digest.clone(),
            input,
            shard,
            issued: now()?,
            expires: expiry,
            // Unsigned workspace preparation never authorizes a child.
            window_ms: 0,
            steps: 1,
            apply: false,
        };
        let workspace =
            runtime::Workspace::stage(self.spec, &task, &manifest, &mut files[1], &data, &poll)?;
        let staged_us = anchor.elapsed().as_micros();
        // No process was spawned yet. A failed handshake must never issue a
        // dispatch or leave this pre-launch scratch directory in use.
        let last_check = poll();
        let launch = (|| -> io::Result<(Instant, Duration, Signed)> {
            last_check?;
            let offline = match channel {
                Some(link) => link.disconnect()?,
                // A local control has no socket. Its child receives the same
                // post-staging budget, never credit for offline participation.
                None => Instant::now(),
            };
            self.live()?;
            task.issued = now()?;
            check(task.issued >= start && task.issued.saturating_add(50) < expiry)?;
            fresh(
                self.d,
                "prepared-step.json",
                &json!({
                    "assignment":task.assignment,"runtime_us":runtime_us,
                    "verified_us":verified_us,"staged_us":staged_us,
                    "connected_preparation":self.remote,"elapsed_us":anchor.elapsed().as_micros()
                }),
            )?;
            let remaining = preparation::remaining(offline.elapsed())?;
            task.window_ms = remaining.as_millis() as u64;
            let signed = sign_device(self.keys, &task.device, self.remote, &task)?;
            fresh(self.d, "dispatch.json", &signed)?;
            Ok((offline, remaining, signed))
        })();
        let (offline, remaining, signed) = match launch {
            Ok(x) => x,
            Err(e) => {
                workspace.finish()?;
                return Err(e);
            }
        };
        let result = self.one(&task, &permit, remaining);
        let dispatch = lab::digest(&encode(&signed)?);
        if let Err(e) = self.settle(&task, &dispatch, result.is_ok(), workspace) {
            fresh(
                self.d,
                "reconcile.json",
                &json!({"assignment":task.assignment,"state":"requires_reconciliation","applied":false}),
            )?;
            return Err(e);
        }
        let mut output = result?;
        self.live()?;
        check(now()? < expiry)?;
        output["closed_at"] = json!(now()?);
        let receipt = sign_device(self.keys, &task.device, self.remote, &output)?;
        fresh(self.d, "quarantine.json", &receipt)?;
        println!(
            "{}",
            json!({"state":"quarantined","assignment":task.assignment,"steps":1,"applied":false})
        );
        Ok(offline)
    }
    fn settle(
        &self,
        task: &Ticket,
        dispatch: &str,
        verified: bool,
        workspace: runtime::Workspace,
    ) -> io::Result<()> {
        let _quiet = crate::ownership::lock_quiescent(self.d)?;
        check(crate::ownership::retained_execution(self.path)?.is_none())?;
        let proof = {
            let value: Value = serde_json::from_slice(&required(self.d, "drained.json")?)?;
            check(
                value["dispatch"] == dispatch
                    && value["tree_empty"] == true
                    && (!verified || value["root_success"] == true),
            )?;
            value
        };
        workspace.finish()?;
        let terminal = sign_device(
            self.keys,
            &task.device,
            self.remote,
            &json!({
            "version":"kvalah.en.terminal/1","assignment":task.assignment,"profile":self.pin,"generation":task.generation,
            "closed_at":now()?,"proof":proof,"numerics":verified,"applied":false}),
        )?;
        fresh(self.d, "terminal.json", &terminal)
    }
    fn one(&self, t: &Ticket, permit: &str, remaining: Duration) -> io::Result<Value> {
        let started = Instant::now();
        let mut stage = Stage::spawn(self.path, "train", 24)?;
        let writer = stage.input.as_mut().ok_or_else(invalid)?;
        writer.write_all(permit.as_bytes())?;
        writer.flush()?;
        let output = stage.read()?;
        stage.write(json!({"op":"close"}))?;
        drop(stage.input.take());
        check(stage.process.wait()?.success())?;
        self.live()?;
        let mut verified = verify_result(t, &output, self.remote)?;
        verified["elapsed_us"] = json!(started.elapsed().as_micros());
        verified["stage"] = json!(stage.verified_stage.take().ok_or_else(invalid)?);
        self.d
            .create(
                "sample.json",
                &stage.first_envelope.take().ok_or_else(invalid)?,
            )
            .map_err(io::Error::other)?;
        check(started.elapsed() < remaining && now()? + 20 < t.expires)?;
        Ok(verified)
    }
}
fn checked_read(file: &mut File, size: usize, digest: &str) -> io::Result<Vec<u8>> {
    check(file.metadata()?.len() == size as u64)?;
    file.rewind()?;
    let mut raw = vec![0; size];
    file.read_exact(&mut raw)?;
    check(lab::digest(&raw) == digest)?;
    Ok(raw)
}
fn verify_result(t: &Ticket, v: &Value, remote: bool) -> io::Result<Value> {
    use kvalah_coordinator::paired::cohort::audit::Chain;
    check(
        v["assignment"] == t.assignment
            && v["activation"] == t.input.activation
            && v["model"] == tail::FILE
            && v["targets"] == 16
            && v["tensor_count"] == 50
            && v["seed"] == 39017
            && v["frozen"] == true
            && v["isolation_checks"] == 3
            && v["backend"]
                == if remote && t.shard == 1 {
                    "MLX"
                } else {
                    "CUDA"
                }
            && v["device"]
                .as_str()
                .is_some_and(|x| x.contains(device(remote, t.shard)))
            && v["pid"].as_u64().is_some_and(|n| n > 0)
            && v["peak_bytes"].as_u64().is_some_and(|n| n > 0)
            && v["step_us"].as_u64().is_some_and(|n| n > 0)
            && v["loss"].as_f64().is_some_and(|x| x.is_finite() && x >= 0.)
            && v["logits"].as_array().is_some_and(|l| {
                l.len() == 64 && l.iter().all(|x| x.as_f64().is_some_and(f64::is_finite))
            }),
    )?;
    let grad = STANDARD
        .decode(v["gradient"].as_str().ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    let parent = vec![0; BYTES];
    let pin = lab::digest(&parent);
    let mut adam = Adam::new(&parent, &pin)?;
    let mut audit = Chain::start(&parent, &pin)?;
    adam.step(1, &grad)?;
    let (b, m, vv) = adam.state();
    let states = [b, m, vv].map(bytes);
    let pins = states.each_ref().map(|x| lab::digest(x));
    let norm = audit.verify(1, &grad, &pins[0], [&pins[1], &pins[2]])?;
    check(norm.before > 0. && pins[0] != pin)?;
    Ok(
        json!({"version":"kvalah.en.quarantine/1","assignment":t.assignment,"profile":t.profile,"generation":t.generation,
        "activation":t.input.activation,"parent":pin,"gradient_sha256":lab::digest(&grad),"child":pins[0],
        "moments":[pins[1],pins[2]],"norm":norm.before,"checked_steps":1,"applied":false,"shard":t.shard,
        "measurement":{"device":v["device"],"backend":v["backend"],"pid":v["pid"],"runtime":v["runtime"],"spans":v["spans"],
        "peak_bytes":v["peak_bytes"],"step_us":v["step_us"],"logits":v["logits"],"loss":v["loss"]}}),
    )
}
fn device(remote: bool, shard: usize) -> &'static str {
    if remote && shard == 1 {
        "M1 Pro"
    } else if remote {
        "RTX 2070"
    } else {
        "RTX 5070 Laptop"
    }
}

pub(in super::super::super) fn compute(
    path: &Path,
    d: &Directory,
    raw: &[u8],
    mode: &OsStr,
    args: &[OsString],
) -> io::Result<()> {
    check(
        cfg!(feature = "lab-engine") && args.len() == 2 && args[0] == "train" && args[1] == "24",
    )?;
    #[cfg(windows)]
    if mode == "--pair-guardian" {
        let dispatch = lab::digest(&required(d, "dispatch.json")?);
        let success = windows::guardian_outcome(path, "train", 24)?;
        let _quiet = crate::ownership::lock_quiescent(d)?;
        check(crate::ownership::retained_execution(path)?.is_none())?;
        fresh(
            d,
            "drained.json",
            &json!({"dispatch":dispatch,"root_success":success,"at":now()?,"tree_empty":true}),
        )?;
        return check(success);
    }
    check(mode == "--pair-compute")?;
    #[cfg(windows)]
    check(windows::attached()?)?;
    let cfg: Profile = serde_json::from_slice(raw)?;
    let scope = cfg.scope()?;
    let (spec, remote) = match &cfg {
        Profile::Step { policy } if !policy.issuer => {
            (policy.executor.as_ref().ok_or_else(invalid)?, true)
        }
        Profile::Control { control } => (&control.executor, false),
        _ => return Err(invalid()),
    };
    let pin = lab::digest(raw);
    let session = lab::check(path, &pin, scope, false)?;
    let member = lab::digest(&required(d, "leaf.der")?);
    let signed: Signed = serde_json::from_slice(&required(d, "dispatch.json")?)?;
    let t: Ticket = signed.verify(&member, remote)?;
    let mut secret = [0; 64];
    io::stdin().read_exact(&mut secret)?;
    let assignment = lab::digest(&required(d, "assigned.json")?);
    check(
        t.version == "kvalah.en.dispatch/1"
            && t.scope == scope
            && t.device == member
            && t.profile == pin
            && t.generation == session.generation
            && t.executor == spec.runtime_digest
            && (8000..=30000).contains(&t.window_ms)
            && t.steps == 1
            && !t.apply
            && t.consumed_by == lab::digest(&secret)
            && t.assignment == assignment
            && EN.get(t.shard) == Some(&t.input.activation.as_str())
            && t.issued <= now()?
            && now()? < t.issued + 8
            && t.expires > now()? + 40
            && t.expires <= session.expires
            && t.expires <= t.issued + 120,
    )?;
    t.input.verify(packet_index(t.shard, remote)?)?;
    let deadline = now()?;
    let start = Instant::now();
    let remaining_ms = t
        .window_ms
        .saturating_sub((deadline.saturating_sub(t.issued) + 1) * 1000);
    check(remaining_ms >= 5000)?;
    fresh(
        d,
        "consumed.json",
        &json!({"assignment":assignment,"time":deadline}),
    )?;
    #[cfg(target_os = "macos")]
    let mut compiler = metal_cache::Scratch::new()?;
    let mut command = spec.command(
        &t,
        remote,
        #[cfg(target_os = "macos")]
        &compiler,
    )?;
    fresh(
        d,
        "stage-start.json",
        &json!({"time":now()?,"assignment":assignment}),
    )?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let owner = WorkerOwnership::with_source(path.to_path_buf(), Some("desktop".into()));
    let mut permit = Box::new(owner.take(Workload::Training)?);
    let uuid = spec.uuid.clone();
    let admission = (|| -> io::Result<Monitor> {
        let mut monitor = Monitor::new(path, &uuid, true)?;
        monitor.paired_profile = true;
        let own = path.to_path_buf();
        let policy = monitor.governor.policy();
        check(
            policy.gpu_target_pct <= 25
                && policy.cpu_target_pct <= 25
                && monitor.governor.remaining_wall_ms() >= 50000,
        )?;
        monitor.one_shot = Some(Box::new(move || {
            let at = now()?;
            if start.elapsed() >= Duration::from_millis(remaining_ms.saturating_sub(2000)) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "quarantine child window exhausted",
                ));
            }
            check(at >= deadline && at + 20 < t.expires)
                .map_err(|_| io::Error::other("quarantine assignment deadline"))?;
            check(lab::check(&own, &pin, scope, false)?.generation == session.generation)
                .map_err(|_| io::Error::other("quarantine generation changed"))?;
            if let Profile::Step { policy } = &cfg {
                lab::check(
                    &policy.delivery,
                    &policy.delivery_config,
                    if policy.leg == 0 {
                        "en-pull/2"
                    } else {
                        "en-resume-pull/2"
                    },
                    false,
                )?;
            }
            Ok(())
        }));
        monitor.check(true)?;
        #[cfg(windows)]
        {
            let reserve = (monitor.governor.policy().min_free_vram_gib * 1073741824.).ceil() as u64;
            check(kvalah_coordinator::paired::engine01::Plan::fits(
                monitor.sample()?.free_bytes,
                reserve,
            ))?;
        }
        #[cfg(target_os = "macos")]
        crate::http::compute::mlx_preflight::Memory::sample()
            .and_then(|m| {
                m.suffix_budget(
                    monitor.governor.policy(),
                    kvalah_coordinator::paired::engine01::Plan::REQUIRED,
                )
            })
            .map_err(|_| invalid())?;
        monitor.check(false)?;
        fresh(
            d,
            "stage-admission.json",
            &json!({"time":now()?,"assignment":assignment}),
        )?;
        Ok(monitor)
    })();
    #[cfg(windows)]
    let mut monitor = admission?;
    #[cfg(target_os = "macos")]
    let mut monitor = match admission {
        Ok(m) => m,
        Err(refused) => {
            // No dispatch transition was attempted and command has never run.
            (*permit).cancel_unstarted()?;
            record_drained(path, d, false, false)?;
            return Err(refused);
        }
    };
    permit.before_dispatch()?;
    #[cfg(windows)]
    {
        monitor.execute(path, command, "train", false, false)?;
        permit.quiesced()?;
    }
    #[cfg(target_os = "macos")]
    compiler.dispatch();
    #[cfg(target_os = "macos")]
    monitor.execute_observed(path, command, "train", false, false, |success| {
        // Sandbox forbids fork. The original group was retired and waited
        // for and the Governor persisted its charge even on a failed step.
        permit.quiesced()?;
        record_drained(path, d, true, success)?;
        compiler.retire()?;
        fresh(
            d,
            "metal-retired.json",
            &json!({"assignment":assignment,"private_frontend_removed":true}),
        )
    })?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn record_drained(path: &Path, d: &Directory, launched: bool, success: bool) -> io::Result<()> {
    let dispatch = lab::digest(&required(d, "dispatch.json")?);
    let _quiet = crate::ownership::lock_quiescent(d)?;
    check(crate::ownership::retained_execution(path)?.is_none())?;
    fresh(
        d,
        "drained.json",
        &json!({"dispatch":dispatch,"root_success":success,
        "at":now()?,"tree_empty":true,"launched":launched,"group_waited":launched}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_use_survives_reopen_and_conflict() {
        let root = tempfile::tempdir().unwrap();
        let write = |value| {
            fresh(
                &Directory::open(root.path()).unwrap(),
                "consumed.json",
                &value,
            )
        };
        write(json!({"assignment":EN[0]})).unwrap();
        assert!(write(json!({"assignment":EN[0]})).is_err());
        assert!(write(json!({"assignment":EN[1]})).is_err());
        let d = Directory::open(root.path()).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&required(&d, "consumed.json").unwrap()).unwrap()["assignment"],
            EN[0]
        );
    }
    #[test]
    fn control_never_accepts_delivery_or_a_caller_supplied_program() {
        for value in [
            json!({"operation":"en-control/1","control":{"apply":true}}),
            json!({"operation":"en-control/1","program":"exec"}),
            json!({"operation":"en-delivery/2","executor":true}),
        ] {
            assert!(serde_json::from_value::<Profile>(value).is_err());
        }
    }
    #[cfg(feature = "lab-engine")]
    #[test]
    #[ignore = "requires original private EN prefix"]
    fn real_activation_rejects_rebinding_and_bit_damage() {
        let path = PathBuf::from(std::env::var_os("KVALAH_ENGINE02_CONTROL").unwrap());
        let d = Directory::open(&path).unwrap();
        let p: Prefix = serde_json::from_slice(&required(&d, "prefix.json").unwrap()).unwrap();
        p.verify(0).unwrap();
        assert!(p.verify(1).is_err());
        let mut f = d.open_file("x02.bin").unwrap();
        let mut buf = checked_read(&mut f, activation_bytes(0), EN[0]).unwrap();
        assert!(checked_read(&mut f, activation_bytes(0), EN[1]).is_err());
        buf[0] ^= 1;
        let mut copy = tempfile::tempfile().unwrap();
        copy.write_all(&buf).unwrap();
        assert!(checked_read(&mut copy, activation_bytes(0), EN[0]).is_err());
    }
}
