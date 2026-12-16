//! Each child must prove its outcome. An absent receipt is never retry permission.
use super::*;

pub(super) const MAX_LEGS: u8 = 9;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    generation: u64,
    pin: String,
    leg: u8,
    batch: u8,
    nonce: [u8; 32],
}

impl Registration {
    pub(super) fn pull_scope(&self) -> &'static str {
        if self.recovery {
            "en-resume-pull/2"
        } else {
            "en-pull/2"
        }
    }
}
impl Context<'_> {
    pub(super) fn descriptor(&self) -> usize {
        self.registration.slot - 1 + 2 * usize::from(self.batch)
    }
    pub(super) fn label(&self, key: &str) -> String {
        if self.leg == 0 {
            key.into()
        } else {
            format!("leg-{}-{key}", self.leg)
        }
    }
    pub(super) fn source_name(&self, key: &str) -> String {
        let stem = ["", "next-", "third-"][usize::from(self.batch)];
        if matches!(key, "prefix.json" | "x02.bin" | "origin.json") {
            format!("{stem}{key}")
        } else {
            key.into()
        }
    }
    pub(super) fn previous(&self) -> io::Result<Option<(String, Grant)>> {
        if self.leg <= 1 {
            return Ok(None);
        }
        let key = format!("leg-{}-grant.json", self.leg - 1);
        let raw = self
            .d
            .read(&key, FRAME as u64)
            .map_err(io::Error::other)?
            .ok_or_else(invalid)?;
        let env: Signed = serde_json::from_slice(&raw)?;
        let grant: Grant = env.verify(&self.registration.members[0], false)?;
        check(
            grant.recipient == self.registration.members[self.registration.slot]
                && grant.issuer == self.registration.members[0]
                && grant.version == VERSION
                && grant.leg.checked_add(1) == Some(self.leg),
        )?;
        Ok(Some((lab::digest(&raw), grant)))
    }
    pub(super) fn check_continuity(&self, grant: &Grant) -> io::Result<()> {
        check(grant.leg == self.leg && grant.round == self.batch)?;
        if let Some((_, old)) = self.previous()? {
            check(
                old.generation == grant.generation
                    && old.hello != grant.hello
                    && old.layouts[..3] == grant.layouts[..3]
                    && old.worker_generation == grant.worker_generation
                    && grant.job_until == old.job_until
                    && grant.issued >= old.issued,
            )?;
            if old.round != grant.round {
                check(
                    old.round.checked_add(1) == Some(grant.round)
                        && grant.attempt == 1
                        && old.job != grant.job
                        && old.layouts[3] != grant.layouts[3],
                )?;
                let key = format!("leg-{}-finished.json", self.leg - 1);
                let last: Value = serde_json::from_slice(&required(self.d, &key)?)?;
                check(last["job"] == old.job && last["batch"] == old.round)?;
            } else {
                check(
                    old.job == grant.job
                        && old.layouts == grant.layouts
                        && old.attempt.checked_add(1) == Some(grant.attempt)
                        && old.source_commit == grant.source_commit
                        && old.producer_binary == grant.producer_binary
                        && encode(&old.prefix)? == encode(&grant.prefix)?,
                )?;
            }
        } else {
            check(grant.round == 0 && grant.attempt == 1)?;
        }
        Ok(())
    }

    pub(super) fn witness(&self, id: u32, success: bool) -> io::Result<(&'static str, String)> {
        let opened: Value =
            serde_json::from_slice(&required(self.d, &self.label("opening.json"))?)?;
        check(opened["pid"] == id && opened["batch"] == self.batch)?;
        let terminal: Value =
            serde_json::from_slice(&required(self.d, &self.label("terminal.json"))?)?;
        check(
            terminal["pid"] == id
                && terminal["leg"] == self.leg
                && terminal["batch"] == self.batch
                && terminal["success"] == success
                && terminal["gpu_requested"] == false,
        )?;
        let key = if self.leg < 3 {
            "break.json"
        } else if success {
            "finished.json"
        } else {
            "renew.json"
        };
        for name in [
            "break.json",
            "finished.json",
            "renew.json",
            "delivered.json",
        ] {
            if name != key && !(name == "delivered.json" && success && self.leg >= 3) {
                check(
                    self.d
                        .read(&self.label(name), FRAME as u64)
                        .map_err(io::Error::other)?
                        .is_none(),
                )?;
            }
        }
        let raw = required(self.d, &self.label(key))?;
        let m: Value = serde_json::from_slice(&raw)?;
        check(m["pid"] == id && m["batch"] == self.batch)?;
        let grant_raw = self
            .d
            .read(&self.label("grant.json"), FRAME as u64)
            .map_err(io::Error::other)?
            .ok_or_else(invalid)?;
        let grant: Grant = serde_json::from_slice::<Signed>(&grant_raw)?
            .verify(&self.registration.members[0], false)?;
        self.check_continuity(&grant)?;
        let kind = match key {
            "break.json" => {
                let n = m["unconfirmed_bytes"].as_u64().ok_or_else(invalid)?;
                check(
                    !success
                        && m["object"] == 2
                        && m["index"] == 1
                        && m["after_durable"] == 0
                        && if self.leg == 1 {
                            n == 0
                        } else {
                            n > 0 && n < FRAME as u64
                        },
                )?;
                "cut"
            }
            "renew.json" => {
                check(
                    !success
                        && m["grant"] == lab::digest(&grant_raw)
                        && m["deadline"] == grant.deadline
                        && m["remaining"]
                            .as_u64()
                            .is_some_and(|x| x > 0 && x <= grant.budget),
                )?;
                self.check_renewal(&grant, &m, &raw, &terminal)?;
                "renew"
            }
            _ => {
                let receipt = required(self.d, &self.label("delivered.json"))?;
                let ready: Ready =
                    serde_json::from_slice::<Signed>(&receipt)?.verify(&grant.recipient, true)?;
                check(
                    success
                        && m["receipt"] == lab::digest(&receipt)
                        && m["job"] == grant.job
                        && ready.job == grant.job
                        && ready.grant == lab::digest(&grant_raw)
                        && ready.checked == grant.layouts
                        && ready.generation == grant.worker_generation,
                )?;
                "ack"
            }
        };
        Ok((kind, lab::digest(&raw)))
    }

    pub(super) fn supervise(mut self) -> io::Result<()> {
        let guard = self
            .d
            .lock_file("supervisor.lock")
            .map_err(io::Error::other)?;
        guard.try_lock().map_err(io::Error::other)?;
        self.active(self.session.expires)?;
        let pid = std::process::id();
        self.save(
            "supervisor.json",
            &json!({"pid":pid,"at":now()?,"generation":self.session.generation}),
        )?;
        for leg in 1..=MAX_LEGS {
            self.leg = leg;
            self.active(self.session.expires)?;
            if let Some((_, g)) = self.previous()? {
                self.active(g.job_until)?;
            }
            let mut nonce = [0; 32];
            getrandom::fill(&mut nonce).map_err(|_| invalid())?;
            let bytes = encode(&Launch {
                generation: self.session.generation,
                pin: self.pin.clone(),
                leg,
                batch: self.batch,
                nonce,
            })?;
            self.save("start.json", &lab::digest(&bytes))?;
            let mut child = Command::new(std::env::current_exe()?)
                .arg(self.path)
                .arg("--engine-transfer")
                .stdin(Stdio::piped())
                .spawn()?;
            let id = child.id();
            let dispatch = child
                .stdin
                .take()
                .ok_or_else(invalid)
                .and_then(|mut pipe| pipe.write_all(&bytes));
            let exit = child.wait()?;
            // This record precedes any fallible marker, lock or receipt read.
            self.save("exit.json",&json!({"pid":id,"parent":pid,"code":exit.code(),"dispatch":dispatch.is_ok(),"at":now()?,"elapsed_us":self.trace.elapsed()}))?;
            dispatch?;
            let lock = self
                .d
                .lock_file("delivery.lock")
                .map_err(io::Error::other)?;
            let held = lock.try_lock();
            let witness = self.witness(id, exit.success());
            let exists = |name| {
                self.d
                    .read(&self.label(name), 16384)
                    .ok()
                    .map(|x| x.is_some())
            };
            self.save("outcome.json",&json!({"delivery_lock_free":held.is_ok(),"marker_valid":witness.is_ok(),
                "cut":exists("break.json"),"renew":exists("renew.json"),"finished":exists("finished.json"),
                "receipt":exists("delivered.json"),"witness":witness.as_ref().ok(),"pid":id,"batch":self.batch,
                "gpu_permit_requested":false}))?;
            held.map_err(io::Error::other)?;
            let (kind, _) = witness?;
            drop(lock);
            if kind == "ack" {
                if self.batch == 2 {
                    self.d
                        .create(
                            "delivery-complete.json",
                            &encode(&json!({"last":leg,"count":3,"at":now()?}))?,
                        )
                        .map_err(io::Error::other)?;
                    return Ok(());
                }
                self.batch += 1;
            } else if kind == "renew" && self.leg == 3 {
                let m: Value =
                    serde_json::from_slice(&required(self.d, &self.label("renew.json"))?)?;
                let until = m["deadline"].as_u64().ok_or_else(invalid)?;
                while now()? <= until {
                    self.active(self.session.expires)?;
                    std::thread::sleep(Duration::from_millis(150));
                }
                check(self.active(until).is_err())?;
                self.save(
                    "expired.json",
                    &json!({"at":now()?,"deadline":until,"denied":true}),
                )?;
            }
            self.active(self.session.expires)?;
            std::thread::sleep(Duration::from_millis(
                220 + getrandom::u64().map_err(|_| invalid())? % 120,
            ));
        }
        Err(io::Error::other("delivery attempt limit"))
    }

    pub(super) fn child(&mut self) -> io::Result<()> {
        let mut ticket = Vec::new();
        io::stdin().take(1025).read_to_end(&mut ticket)?;
        check(ticket.len() <= 1024 && self.registration.recovery)?;
        let launch: Launch = serde_json::from_slice(&ticket)?;
        check(
            launch.generation == self.session.generation
                && launch.pin == self.pin
                && (1..=MAX_LEGS).contains(&launch.leg)
                && launch.batch < 3,
        )?;
        self.leg = launch.leg;
        self.batch = launch.batch;
        let hash: String = serde_json::from_slice(&required(self.d, &self.label("start.json"))?)?;
        check(hash == lab::digest(&ticket))?;
        self.active(self.session.expires)
    }
    pub(super) fn cut(&self, i: usize, index: usize, partial: usize) -> io::Result<()> {
        if i != 2
            || index != 1
            || !((self.leg == 1 && partial == 0) || (self.leg == 2 && partial > 0))
        {
            return Ok(());
        }
        self.save(
            "break.json",
            &json!({"object":i,"index":index,"unconfirmed_bytes":partial,
            "after_durable":0,"at":now()?,"pid":std::process::id(),"batch":self.batch}),
        )?;
        Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "scheduled delivery interruption",
        ))
    }
}
