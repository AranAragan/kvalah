//! A bounded lab supervisor owns the sequence. Each child must also take
//! delivery.lock. Losing the parent never grants takeover of a live child.
use super::*;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    generation: u64,
    pin: String,
    leg: u8,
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
        if self.leg == 4 {
            2
        } else {
            self.registration.slot - 1
        }
    }
    pub(super) fn label(&self, key: &str) -> String {
        if self.leg == 0 {
            key.into()
        } else {
            format!("leg-{}-{key}", self.leg)
        }
    }
    pub(super) fn source_name(&self, key: &str) -> String {
        if self.leg == 4 && matches!(key, "prefix.json" | "x02.bin" | "origin.json") {
            format!("next-{key}")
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
        check(grant.leg == self.leg)?;
        if let Some((_, old)) = self.previous()? {
            check(
                old.generation == grant.generation
                    && old.hello != grant.hello
                    && old.layouts[..3] == grant.layouts[..3],
            )?;
            if self.leg == 4 {
                check(old.job != grant.job && old.layouts[3] != grant.layouts[3])?;
            } else {
                check(
                    old.job == grant.job
                        && old.layouts == grant.layouts
                        && old.source_commit == grant.source_commit
                        && old.producer_binary == grant.producer_binary,
                )?;
            }
        }
        Ok(())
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
        for leg in 1..=4 {
            self.leg = leg;
            self.active(self.session.expires)?;
            let mut nonce = [0; 32];
            getrandom::fill(&mut nonce).map_err(|_| invalid())?;
            let bytes = encode(&Launch {
                generation: self.session.generation,
                pin: self.pin.clone(),
                leg,
                nonce,
            })?;
            self.save("start.json", &lab::digest(&bytes))?;
            let mut child = Command::new(std::env::current_exe()?)
                .arg(self.path)
                .arg("--engine-transfer")
                .stdin(Stdio::piped())
                .spawn()?;
            let dispatch = child.stdin.take().ok_or_else(invalid)?.write_all(&bytes);
            let id = child.id();
            let exit = child.wait()?;
            dispatch?;
            let expected = if leg < 3 {
                "break.json"
            } else {
                "finished.json"
            };
            let marker = required(self.d, &self.label(expected))?;
            let lock = self
                .d
                .lock_file("delivery.lock")
                .map_err(io::Error::other)?;
            lock.try_lock().map_err(io::Error::other)?;
            check(exit.success() == (leg >= 3))?;
            let opened: Value =
                serde_json::from_slice(&required(self.d, &self.label("opening.json"))?)?;
            check(opened["pid"] == id)?;
            self.save("exit.json",&json!({"pid":id,"parent":pid,"code":exit.code(),"at":now()?,"witness":lab::digest(&marker)}))?;
            drop(lock);
            if leg < 4 {
                self.active(self.session.expires)?;
                let jitter = getrandom::u64().map_err(|_| invalid())? % 120;
                std::thread::sleep(Duration::from_millis(220 + jitter));
            }
        }
        Ok(())
    }

    pub(super) fn child(&mut self) -> io::Result<()> {
        let mut ticket = Vec::new();
        io::stdin().take(1025).read_to_end(&mut ticket)?;
        check(ticket.len() <= 1024 && self.registration.recovery)?;
        let launch: Launch = serde_json::from_slice(&ticket)?;
        check(
            launch.generation == self.session.generation
                && launch.pin == self.pin
                && (1..=4).contains(&launch.leg),
        )?;
        self.leg = launch.leg;
        let hash: String = serde_json::from_slice(&required(self.d, &self.label("start.json"))?)?;
        check(hash == lab::digest(&ticket))?;
        self.active(self.session.expires)
    }

    /// Lab-only fault points use the live transfer. The first cut follows
    /// the durable ledger for weight part 0, the second splits part 1.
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
            "after_durable":0,"at":now()?,"pid":std::process::id()}),
        )?;
        Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "scheduled delivery interruption",
        ))
    }
}
