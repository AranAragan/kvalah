//! One closed, synchronous step per member. This is a separate enrollment.
//! A reviewed diagnostic has no round identifier and cannot become an update.
use super::*;

const COMMIT: &str = kvalah_coordinator::paired::engine01::sync_continue::FIRST;
const SEALED: &str = "checkpoint.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super::super::super::super) struct Round {
    home: PathBuf,
    binary: String,
    signer: String,
    nonce: String,
    parent: String,
    // Slots are always ROG, Mac, MSI in this order, independent of completion.
    roles: [Role; 3],
    control: Reference,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Role {
    path: PathBuf,
    member: String,
}

struct Part {
    checked: Checked,
    summary: Value,
    until: u64,
}

fn message(d: &Directory, name: &str) -> io::Result<Signed> {
    let raw = required(d, name)?;
    let signed: Signed = serde_json::from_slice(&raw)?;
    check(encode(&signed)? == raw)?;
    Ok(signed)
}

fn load(d: &Directory, name: &str) -> io::Result<Vec<u8>> {
    d.read(name, FRAME as u64)
        .map_err(io::Error::other)?
        .ok_or_else(invalid)
}

fn reduce(parts: &[Part; 3]) -> io::Result<Vec<u8>> {
    for (i, p) in parts.iter().enumerate() {
        check(
            p.checked.activation == EN[i]
                && p.checked.delta.len() == BYTES / 4
                && !parts[..i]
                    .iter()
                    .any(|old| old.checked.evidence == p.checked.evidence),
        )?;
    }
    let mut child = Vec::with_capacity(BYTES);
    for index in 0..BYTES / 4 {
        let result = (parts.iter().map(|p| p.checked.delta[index]).sum::<f64>() / 3.) as f32;
        check(result.is_finite())?;
        child.extend_from_slice(&result.to_le_bytes());
    }
    check(child.iter().any(|&x| x != 0))?;
    Ok(child)
}

impl Round {
    pub(in super::super::super::super::super) fn scope(&self) -> io::Result<&'static str> {
        self.control.validate()?;
        check(
            cfg!(windows)
                && self.home.is_absolute()
                && hex(&self.binary, 64)
                && hex(&self.signer, 64)
                && hex(&self.nonce, 64)
                && self.parent == lab::digest(&vec![0; BYTES])
                && kvalah_coordinator::paired::engine01::sync_continue::require_first_parent(
                    &self.parent,
                )
                .is_ok(),
        )?;
        for (i, r) in self.roles.iter().enumerate() {
            check(
                r.path.is_absolute()
                    && r.path != self.home
                    && hex(&r.member, 64)
                    && r.member != self.signer
                    && r.member != self.control.member
                    && !self.roles[..i]
                        .iter()
                        .any(|other| other.path == r.path || other.member == r.member),
            )?;
        }
        Ok("en-a0-commit/1")
    }

    fn local(&self, id: &str) -> io::Result<Part> {
        let role = &self.roles[2];
        let d = Directory::open(&role.path).map_err(io::Error::other)?;
        let raw = required(&d, "engine02.json")?;
        let pin = lab::digest(&raw);
        let Profile::Control { control } = serde_json::from_slice(&raw)? else {
            return Err(invalid());
        };
        check(
            control.shard == 2
                && control.cohort.as_deref() == Some(id)
                && control.scope()? == "en-a0-local/1"
                && control.binary == self.binary
                && lab::digest(&required(&d, "leaf.der")?) == role.member,
        )?;
        let session = lab::check(&role.path, &pin, control.scope()?, false)?;
        let signed = message(&d, "assigned.json")?;
        let code = lab::digest(&encode(&signed)?);
        let job: Value = signed.verify(&role.member, false)?;
        let issued = job["issued"].as_u64().ok_or_else(invalid)?;
        let until = job["expires"].as_u64().ok_or_else(invalid)?;
        check(
            job["version"] == "kvalah.en.a0-local/1"
                && job["cohort"] == id
                && job["weight"] == json!([16, 48])
                && job["parent"] == self.parent
                && job["scope"] == control.scope()?
                && job["runtime"] == self.binary
                && job["descriptor"] == DESCRIPTORS[6]
                && job["input"] == EN[2]
                && job["revision"] == REV
                && job["weights"] == tail::FILE
                && job["data"] == DATASET
                && job["optimizer"] == "adam-v1"
                && job["A"] == A
                && job["profile"] == pin
                && job["generation"] == session.generation
                && job["steps"] == 1
                && job["apply"] == false
                && until <= session.expires
                && issued <= now()?
                && until > issued
                && until - issued <= 120,
        )?;
        let evidence = Evidence::open(&d)?;
        let ticket: Ticket = evidence.ticket.verify(&role.member, false)?;
        check(
            ticket.issued >= issued
                && ticket.expires <= until
                && ticket.profile == pin
                && ticket.generation == session.generation
                && ticket.executor == control.executor.runtime_digest,
        )?;
        let checked = evidence.verify_scope(&role.member, &code, 2, None, true)?;
        let reference = self.control.local(2, &self.binary)?;
        let metrics = compare(&checked, &reference)?;
        let summary = json!({"slot":2,"member":role.member,"assignment":code,"receipt":checked.evidence,
            "profile":pin,"generation":session.generation,"tokens":16,"weight":[16,48],"numbers":metrics,"until":until});
        Ok(Part {
            checked,
            summary,
            until,
        })
    }
    fn remote(&self, id: &str, i: usize) -> io::Result<Part> {
        let role = &self.roles[i];
        let d = Directory::open(&role.path).map_err(io::Error::other)?;
        let original = required(&d, "engine02.json")?;
        let Profile::Step { policy } = serde_json::from_slice(&original)? else {
            return Err(invalid());
        };
        check(
            policy.issuer
                && policy.slot == i + 1
                && policy.local_binary == self.binary
                && policy.cohort.as_deref() == Some(id)
                && policy.scope()? == "en-a0-issue/1",
        )?;
        policy.identity(&d)?;
        let pin = lab::digest(&original);
        let qa = Bound {
            path: &role.path,
            d: &d,
            config: &policy,
            session: lab::check(&role.path, &pin, policy.scope()?, false)?,
            pin,
            domain: lab::digest(&required(&d, "host-binding-v1.json")?),
        };
        let source = Directory::open(&policy.delivery).map_err(io::Error::other)?;
        let raw = required(&source, "engine02.json")?;
        check(lab::digest(&raw) == policy.delivery_config)?;
        let Profile::Delivery { registration: r } = serde_json::from_slice(&raw)? else {
            return Err(invalid());
        };
        check(
            r.coordinator
                && r.slot == i + 1
                && r.peer() == role.member
                && r.members[1] == self.roles[0].member
                && r.members[2] == self.roles[1].member,
        )?;
        let ctx = Context {
            shared: None,
            path: &policy.delivery,
            d: &source,
            session: lab::check(&policy.delivery, &policy.delivery_config, r.scope()?, false)?,
            pin: policy.delivery_config.clone(),
            registration: r,
            leg: policy.leg,
            batch: 0,
            trace: Trace::new()?,
        };
        let (grant, code_grant, receipt) = package(&ctx, &qa)?;
        let r = &ctx.registration;
        let request = message(&d, "requested.json")?;
        let q: Request = request.verify(&role.member, true)?;
        let signed = message(&d, "assigned.json")?;
        let code = lab::digest(&encode(&signed)?);
        let a: One = signed.verify(r.local(), false)?;
        check(
            q.version == A0_REQUEST
                && q.member == role.member
                && q.receipt == receipt
                && q.runtime == r.runtime
                && q.generation > 0
                && hex(&q.binding, 64)
                && a.version == A0_ONE
                && a.request == lab::digest(&encode(&request)?)
                && a.receipt == receipt
                && a.grant == code_grant
                && a.issuer_profile == qa.pin
                && a.issuer_domain == qa.domain
                && a.generation == qa.session.generation
                && a.issued <= now()?
                && a.expires <= q.expires
                && a.expires <= grant.job_until
                && a.expires <= qa.session.expires
                && a.expires <= ctx.session.expires
                && (56..=120).contains(&a.expires.saturating_sub(a.issued))
                && a.terms == offer(r, &grant, &policy, Some(id))?
                && required(&source, &format!("step-{receipt}.json"))? == code.as_bytes(),
        )?;
        let raw = load(&d, "candidate.json")?;
        let header: Header = message(&d, "response-header.json")?.verify(&role.member, true)?;
        check(
            header.version == VERSION
                && header.member == role.member
                && header.generation == q.generation
                && header.assignment == code
                && header.binding != q.binding
                && hex(&header.binding, 64)
                && (30000..=110000).contains(&header.disconnected_ms)
                && header.size == raw.len()
                && header.digest == lab::digest(&raw),
        )?;
        let proof: Evidence = serde_json::from_slice(&raw)?;
        let ticket: Ticket = proof.ticket.verify(&role.member, true)?;
        check(
            ticket.issued >= a.issued
                && ticket.expires <= a.expires
                && ticket.issued < ticket.expires
                && ticket.input.activation == grant.prefix.activation,
        )?;
        let result = proof.verify_scope(&role.member, &code, i, Some(&q), true)?;
        let reference = policy
            .reference
            .as_ref()
            .ok_or_else(invalid)?
            .local(i, &self.binary)?;
        let numbers = compare(&result, &reference)?;
        let reviewed = message(&d, "review.json")?;
        let ack: Value = reviewed.verify(r.local(), false)?;
        let reviewed_at = ack["at"].as_u64().ok_or_else(invalid)?;
        check(
            ack["version"] == VERSION
                && ack["assignment"] == code
                && ack["digest"] == header.digest
                && ack["binding"] == header.binding
                && ack["verified"] == true
                && ack["applied"] == false
                && reviewed_at >= a.issued
                && reviewed_at < a.expires
                && ack["numbers"] == serde_json::from_slice::<Value>(&encode(&numbers)?)?,
        )?;
        let summary = json!({"slot":i,"member":role.member,"assignment":code,"receipt":result.evidence,
             "profile":qa.pin,"generation":qa.session.generation,"review":lab::digest(&encode(&reviewed)?),"tokens":16,"weight":[16,48],
             "numbers":numbers,"until":a.expires});
        Ok(Part {
            checked: result,
            summary,
            until: a.expires,
        })
    }
    fn live(
        &self,
        path: &Path,
        d: &Directory,
        id: &str,
        generation: u64,
        until: u64,
        parts: &[Part; 3],
    ) -> io::Result<()> {
        check(
            lab::digest(&required(d, "engine02.json")?) == id
                && lab::check(path, id, self.scope()?, false)?.generation == generation,
        )?;
        for (i, role) in self.roles.iter().enumerate() {
            let dir = Directory::open(&role.path).map_err(io::Error::other)?;
            let raw = required(&dir, "engine02.json")?;
            let profile: Profile = serde_json::from_slice(&raw)?;
            let digest = lab::digest(&raw);
            let live = lab::check(&role.path, &digest, profile.scope()?, false)?;
            let expected = &parts[i].summary;
            check(
                expected["profile"] == digest
                    && expected["generation"] == live.generation
                    && expected["assignment"] == lab::digest(&required(&dir, "assigned.json")?),
            )?;
            if i < 2 {
                check(expected["review"] == lab::digest(&required(&dir, "review.json")?))?;
            } else {
                check(expected["receipt"] == lab::digest(&required(&dir, "quarantine.json")?))?;
            }
            match profile {
                Profile::Step { policy } if i < 2 && policy.cohort.as_deref() == Some(id) => {
                    policy.identity(&dir)?
                }
                Profile::Control { control } if i == 2 && control.cohort.as_deref() == Some(id) => {
                }
                _ => return Err(invalid()),
            }
        }
        check(now()?.saturating_add(2) < until)
    }

    pub(in super::super::super::super::super) fn run(
        &self,
        path: &Path,
        d: &Directory,
        id: &str,
        session: lab::Session,
        mode: &OsStr,
    ) -> io::Result<()> {
        let key = lab::digest(&required(d, "leaf.der")?);
        check(
            (mode == "--engine-deliver" || mode == "--engine-inspect")
                && self.home == path
                && self.binary == binary()?
                && key == self.signer,
        )?;
        let lock = d.lock_file("pair.lock").map_err(io::Error::other)?;
        lock.try_lock().map_err(io::Error::other)?;
        let start = Instant::now();
        let wall = now()?;
        let parts = [self.remote(id, 0)?, self.remote(id, 1)?, self.local(id)?];
        let until = parts
            .iter()
            .map(|p| p.until)
            .min()
            .ok_or_else(invalid)?
            .min(session.expires);
        let child = reduce(&parts)?;
        let digest = lab::digest(&child);
        let manifest = json!({"version":COMMIT,"cohort":id,"generation":session.generation,
            "parent":self.parent,"A":A,"child":digest,"parameter":"self_attn.o_proj.B",
            "shape":[4,896,8],"dtype":"f32le","revision":REV,"subset":tail::FILE,
            "seed":39017,"steps":3,"targets":48,"roles":parts.each_ref().map(|p|&p.summary),
            "weights":STANDARD.encode(&child)});
        let expected = encode(&manifest)?;
        let current = d.read(SEALED, FRAME as u64).map_err(io::Error::other)?;
        let replay = current.is_some();
        if !replay {
            check(mode == "--engine-deliver")?;
            let signed = sign_device(d, &key, false, &manifest)?;
            let blob = encode(&signed)?;
            check(blob.len() <= FRAME)?;
            self.live(path, d, id, session.generation, until, &parts)?;
            check(
                wall.saturating_add(start.elapsed().as_secs())
                    .abs_diff(now()?)
                    <= 2,
            )?;
            // One exclusive, synced link is the entire transition. No separate
            // pointer, mutable counter or Adam side file can advance alone.
            d.create(SEALED, &blob).map_err(io::Error::other)?;
        }
        let raw = load(d, SEALED)?;
        let seal: Signed = serde_json::from_slice(&raw)?;
        let stored: Value = seal.verify(&key, false)?;
        check(
            encode(&seal)? == raw
                && bytes64(&json!(seal.payload))? == expected
                && bytes64(&stored["weights"])? == child
                && stored["child"] == digest,
        )?;
        // An inspect can verify an existing acceptance. It never creates one.
        let host = lab::checkpoint_store(path, id, self.scope()?, session.generation)?;
        if mode == "--engine-deliver" {
            self.live(path, d, id, session.generation, until, &parts)?;
            accepted::publish(&host, &key, id, &raw)?;
        } else {
            check(accepted::read(&host, &key, id)?.checkpoint == lab::digest(&raw))?;
        }
        println!(
            "{}",
            json!({"cohort":id,"parent":self.parent,"child":digest,
            "checkpoint":lab::digest(&raw),"steps":3,"replay":replay})
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a0_is_local_only_for_the_third_distinct_batch() {
        assert!(packet_index(2, true).is_err());
        assert_eq!(packet_index(2, false).unwrap(), 6);
        assert!(packet_index(usize::MAX, false).is_err());
        assert!(packet_index(3, false).is_err());
        assert!(serde_json::from_value::<Round>(json!({"apply":true})).is_err());
        for i in 0..3 {
            assert!(!EN[..i].contains(&EN[i]));
            assert!(hex(EN[i], 64));
        }
    }
    #[cfg(feature = "lab-engine")]
    #[test]
    #[ignore = "requires sealed local EN control and trust anchor"]
    fn a_signed_diagnostic_cannot_contribute_even_after_cold_reopen() {
        let path = PathBuf::from(std::env::var_os("KVALAH_ENGINE02_QUARANTINE").unwrap());
        let member = std::env::var("KVALAH_ENGINE02_CONTROL_MEMBER").unwrap();
        let dir = Directory::open(&path).unwrap();
        let proof = Evidence::open(&dir).unwrap();
        let ticket: Ticket = proof.ticket.verify(&member, false).unwrap();
        let id = lab::digest(&required(&dir, "assigned.json").unwrap());
        proof.check(&member, &id, ticket.shard, None).unwrap();
        assert!(
            proof
                .verify_scope(&member, &id, ticket.shard, None, true)
                .is_err()
        );
        assert!(dir.read(SEALED, FRAME as u64).unwrap().is_none());
    }
}
