//! Closed, non-applying review of an isolated one-step result. The request,
//! original appointment and terminal evidence are bound to different messages.
//! The coordinator checks the exact original bytes against its own local control.
use super::*;

pub(in super::super::super::super) mod round;
const VERSION: &str = "kvalah.en.audit/1";
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct Reference {
    path: PathBuf,
    member: String,
    receipt: String,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    ticket: Signed,
    stage: Value,
    terminal: Signed,
    receipt: Signed,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Header {
    version: String,
    binding: String,
    assignment: String,
    generation: u64,
    member: String,
    size: usize,
    digest: String,
    disconnected_ms: u64,
}
pub(in super::super) struct Checked {
    evidence: String,
    activation: String,
    gradient: Vec<f64>,
    delta: Vec<f64>,
    logits: Vec<f64>,
    loss: f64,
}
fn numeric(v: &Value) -> io::Result<f64> {
    v.as_f64().filter(|n| n.is_finite()).ok_or_else(invalid)
}
fn bytes64(v: &Value) -> io::Result<Vec<u8>> {
    STANDARD
        .decode(v.as_str().ok_or_else(invalid)?)
        .map_err(|_| invalid())
}
fn values(raw: &[u8]) -> io::Result<Vec<f64>> {
    check(raw.len() == BYTES)?;
    let v: Vec<_> = raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|x| f64::from(f32::from_le_bytes(*x)))
        .collect();
    check(v.iter().all(|n| n.is_finite()))?;
    Ok(v)
}
impl Evidence {
    fn open(d: &Directory) -> io::Result<Self> {
        let get =
            |name: &str| -> io::Result<Signed> { Ok(serde_json::from_slice(&required(d, name)?)?) };
        let raw = d
            .read("sample.json", FRAME as u64)
            .map_err(io::Error::other)?
            .ok_or_else(invalid)?;
        Ok(Self {
            ticket: get("dispatch.json")?,
            stage: serde_json::from_slice(&raw)?,
            terminal: get("terminal.json")?,
            receipt: get("quarantine.json")?,
        })
    }
    fn check(
        &self,
        member: &str,
        assignment: &str,
        shard: usize,
        request: Option<&Request>,
    ) -> io::Result<Checked> {
        self.verify_scope(member, assignment, shard, request, false)
    }
    fn verify_scope(
        &self,
        member: &str,
        assignment: &str,
        shard: usize,
        request: Option<&Request>,
        cohort: bool,
    ) -> io::Result<Checked> {
        let remote = request.is_some();
        let index = packet_index(shard, remote)?;
        let ticket: Ticket = self.ticket.verify(member, remote)?;
        let end: Value = self.terminal.verify(member, remote)?;
        let receipt: Value = self.receipt.verify(member, remote)?;
        let sample = bytes64(&self.stage["receipt"])?;
        UnparsedPublicKey::new(&ED25519, bytes64(&self.stage["key"])?)
            .verify(&sample, &bytes64(&self.stage["signature"])?)
            .map_err(|_| invalid())?;
        let stage: Value = serde_json::from_slice(&sample)?;
        check(
            ticket.version == "kvalah.en.dispatch/1"
                && ticket.steps == 1
                && !ticket.apply
                && ticket.device == member
                && ticket.shard == shard
                && ticket.input.activation == EN[shard]
                && ticket.assignment == assignment
                && ticket.generation > 0
                && ticket.scope
                    == match (remote, cohort) {
                        (true, true) => "en-a0-worker/1",
                        (false, true) => "en-a0-local/1",
                        (true, false) => "en-step-isolated/1",
                        (false, false) => "en-step-control/1",
                    }
                && end["version"] == "kvalah.en.terminal/1"
                && end["numerics"] == true
                && end["applied"] == false
                && end["proof"]["dispatch"] == lab::digest(&encode(&self.ticket)?)
                && end["proof"]["root_success"] == true
                && end["proof"]["tree_empty"] == true
                && (!(remote && shard == 1)
                    || (end["proof"]["launched"] == true && end["proof"]["group_waited"] == true))
                && stage["payload"]["seq"] == 0
                && stage["payload"]["role"] == "train"
                && stage["session"].is_string()
                && receipt["stage"] == lab::digest(&sample)
                && ticket.expires > ticket.issued
                && ticket.expires - ticket.issued <= 120,
        )?;
        ticket.input.verify(index)?;
        for v in [&receipt, &end] {
            let closed = v["closed_at"].as_u64().ok_or_else(invalid)?;
            check(
                closed >= ticket.issued
                    && closed < ticket.expires
                    && v["generation"] == ticket.generation
                    && v["profile"] == ticket.profile
                    && v["assignment"] == assignment,
            )?;
        }
        if let Some(q) = request {
            check(
                ticket.profile == q.profile
                    && ticket.generation == q.generation
                    && q.member == member
                    && ticket.expires <= q.expires,
            )?;
        }
        let result = &stage["payload"]["result"];
        let expected = verify_result(&ticket, result, remote)?;
        for field in [
            "assignment",
            "version",
            "parent",
            "activation",
            "shard",
            "checked_steps",
            "applied",
            "child",
            "moments",
            "gradient_sha256",
        ] {
            check(receipt[field] == expected[field])?;
        }
        let grad = bytes64(&result["gradient"])?;
        let init = vec![0; BYTES];
        let mut adam = Adam::new(&init, &lab::digest(&init))?;
        adam.step(1, &grad)?;
        Ok(Checked {
            evidence: lab::digest(&encode(&self.receipt)?),
            activation: ticket.input.activation,
            gradient: values(&grad)?,
            delta: values(&bytes(adam.state().0))?,
            loss: numeric(&result["loss"])?,
            logits: result["logits"]
                .as_array()
                .ok_or_else(invalid)?
                .iter()
                .map(numeric)
                .collect::<io::Result<_>>()?,
        })
    }
}
impl Reference {
    pub(in super::super) fn validate(&self) -> io::Result<()> {
        check(self.path.is_absolute() && hex(&self.member, 64) && hex(&self.receipt, 64))
    }
    pub(in super::super) fn local(&self, index: usize, exe: &str) -> io::Result<Checked> {
        self.validate()?;
        let packet = packet_index(index, false)?;
        let d = Directory::open(&self.path).map_err(io::Error::other)?;
        let proof = Evidence::open(&d)?;
        check(
            self.receipt == lab::digest(&encode(&proof.receipt)?)
                && self.member == lab::digest(&required(&d, "leaf.der")?),
        )?;
        let raw = required(&d, "assigned.json")?;
        let job: Value = serde_json::from_slice::<Signed>(&raw)?.verify(&self.member, false)?;
        check(
            job["version"] == "kvalah.en.control/1"
                && job["runtime"] == exe
                && job["input"] == EN[index]
                && job["descriptor"] == DESCRIPTORS[packet]
                && job["weights"] == tail::FILE
                && job["data"] == DATASET
                && job["apply"] == false
                && job["steps"] == 1,
        )?;
        proof.check(&self.member, &lab::digest(&raw), index, None)
    }
}
fn agreement(actual: &[f64], reference: &[f64]) -> io::Result<(f64, f64, f64)> {
    check(actual.len() == reference.len() && !actual.is_empty())?;
    let (mut aa, mut rr, mut ar, mut diff, mut peak) = (0., 0., 0., 0., 0.0_f64);
    for (&a, &b) in actual.iter().zip(reference) {
        aa += a * a;
        rr += b * b;
        ar += a * b;
        diff += (a - b) * (a - b);
        peak = peak.max((a - b).abs());
    }
    check(aa > 0. && rr > 0. && [aa, rr, ar, diff].iter().all(|n| n.is_finite()))?;
    Ok((ar / (aa.sqrt() * rr.sqrt()), (diff / rr).sqrt(), peak))
}
fn compare(actual: &Checked, reference: &Checked) -> io::Result<Value> {
    check(actual.activation == reference.activation)?;
    let loss = (actual.loss - reference.loss).abs();
    let logits = agreement(&actual.logits, &reference.logits)?;
    let gradient = agreement(&actual.gradient, &reference.gradient)?;
    let update = agreement(&actual.delta, &reference.delta)?;
    check(
        loss <= 0.05
            && logits.1 <= 0.02
            && logits.2 <= 0.02
            && gradient.0 >= 0.995
            && gradient.1 <= 0.10
            && update.0 >= 0.95
            && update.1 <= 0.32,
    )?;
    Ok(
        json!({"loss_abs":loss,"logits":logits,"gradient":gradient,"update":update,
         "order":["cosine","relative_l2","absolute_max"],"control":reference.evidence,"result":actual.evidence}),
    )
}

pub(in super::super) fn exchange(
    qa: &Bound<'_>,
    ctx: &Context<'_>,
    req: &Request,
    job: &One,
    code: &str,
    offline: Instant,
) -> io::Result<()> {
    let issuer = qa.config.issuer;
    let slot = ctx.registration.slot;
    let guard = || {
        qa.check()?;
        ctx.active(ctx.session.expires)?;
        check(
            now()?.saturating_add(5) < job.expires && offline.elapsed() < Duration::from_secs(110),
        )
    };
    let reference = qa
        .config
        .reference
        .as_ref()
        .map(|v| v.local(slot - 1, &qa.config.local_binary))
        .transpose()?;
    check(reference.is_some() == issuer)?;
    if !issuer {
        guard()?;
        check(offline.elapsed() < Duration::from_secs(30))?;
        while offline.elapsed() < Duration::from_secs(30) {
            guard()?;
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let elapsed = offline.elapsed().as_millis() as u64;
    let _lane = if issuer {
        None
    } else {
        Some(lab::delivery_lane(ctx.path)?)
    };
    let mut socket = ctx.connect_checked(guard)?;
    let binding = lab::digest(&socket.binding());
    check(binding != req.binding)?;
    let mut metrics = window::Metrics::default();
    let poll = |_: &'static str, _: usize, _: usize| guard();
    let outcome = if let Some(control) = reference {
        let header: Signed = recv(&mut socket)?;
        let h: Header = header.verify(ctx.registration.peer(), true)?;
        check(
            offline.elapsed() >= Duration::from_secs(29)
                && h.version == VERSION
                && h.member == req.member
                && h.generation == req.generation
                && h.assignment == code
                && h.binding == binding
                && (30000..=110000).contains(&h.disconnected_ms)
                && hex(&h.digest, 64)
                && (1..=FRAME).contains(&h.size),
        )?;
        let mut data = vec![0; h.size];
        check(window::Part::new(code, 0, 0, h.size)?.receive(
            &mut socket,
            &mut data,
            &mut metrics,
            poll,
        )?)?;
        guard()?;
        check(lab::digest(&data) == h.digest)?;
        qa.d.create("candidate.json", &data)
            .map_err(io::Error::other)?;
        let proof: Evidence = serde_json::from_slice(&data)?;
        let ticket: Ticket = proof.ticket.verify(&req.member, true)?;
        check(ticket.expires <= job.expires && ticket.issued.saturating_add(5) >= job.issued)?;
        let result = proof.verify_scope(
            &req.member,
            code,
            slot - 1,
            Some(req),
            job.version == A0_ONE,
        )?;
        let numbers = compare(&result, &control)?;
        guard()?;
        let decision = ctx.sign(
            &json!({"version":VERSION,"assignment":code,"digest":h.digest,
            "binding":binding,"verified":true,"applied":false,"numbers":numbers,"at":now()?}),
        )?;
        fresh(qa.d, "response-header.json", &header)?;
        fresh(qa.d, "review.json", &decision)?;
        guard()?;
        send(&mut socket, &decision)?;
        decision
    } else {
        let proof = Evidence::open(qa.d)?;
        let checked = proof.verify_scope(
            ctx.registration.local(),
            code,
            slot - 1,
            Some(req),
            job.version == A0_ONE,
        )?;
        let data = encode(&proof)?;
        check(data.len() <= FRAME)?;
        let digest = lab::digest(&data);
        let header = ctx.sign(&Header {
            version: VERSION.into(),
            binding: binding.clone(),
            member: req.member.clone(),
            generation: req.generation,
            assignment: code.into(),
            digest: digest.clone(),
            size: data.len(),
            disconnected_ms: elapsed,
        })?;
        fresh(qa.d, "response-header.json", &header)?;
        guard()?;
        send(&mut socket, &header)?;
        let pacer = TrafficController::automatic();
        let mut feedback =
            window::Feedback::new(&pacer, if slot == 1 { "slot1" } else { "slot2" })?;
        window::Part::new(code, 0, 0, data.len())?.transmit(
            &mut socket,
            &data,
            &mut feedback,
            &mut metrics,
            false,
            poll,
        )?;
        let decision: Signed = recv(&mut socket)?;
        guard()?;
        let ack: Value = decision.verify(ctx.registration.peer(), false)?;
        check(
            ack["version"] == VERSION
                && ack["assignment"] == code
                && ack["digest"] == digest
                && ack["binding"] == binding
                && ack["verified"] == true
                && ack["applied"] == false
                && ack["numbers"]["result"] == checked.evidence,
        )?;
        fresh(qa.d, "review.json", &decision)?;
        decision
    };
    fresh(
        qa.d,
        "reviewed.json",
        &json!({"assignment":code,"binding":binding,"review":lab::digest(&encode(&outcome)?),
        "tls":socket.traffic(),"window":metrics.summary(),"reconnect_after_ms":elapsed,
        "verified":true,"applied":false}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_header_is_not_a_receipt_or_an_assignment() {
        for raw in [
            r#"{}"#,
            r#"{"signature":"","leaf":"","payload":""}"#,
            r#"{"version":"kvalah.en.step/1","binding":"old"}"#,
        ] {
            assert!(serde_json::from_str::<Evidence>(raw).is_err());
            assert!(serde_json::from_str::<Header>(raw).is_err());
        }
        assert!(agreement(&[], &[]).is_err());
        assert!(values(&[]).is_err());
    }
    #[cfg(feature = "lab-engine")]
    #[test]
    #[ignore = "requires a sealed private EN quarantine sample and an independent leaf pin"]
    fn check_private_control_before_remote_review() {
        let path = PathBuf::from(std::env::var_os("KVALAH_ENGINE02_QUARANTINE").unwrap());
        let d = Directory::open(&path).unwrap();
        let member = std::env::var("KVALAH_ENGINE02_CONTROL_MEMBER").unwrap();
        let receipt = std::env::var("KVALAH_ENGINE02_CONTROL_RECEIPT").unwrap();
        let exe = std::env::var("KVALAH_ENGINE02_CONTROL_BINARY").unwrap();
        let item = Reference {
            path,
            member,
            receipt,
        };
        let assignment = lab::digest(&required(&d, "assigned.json").unwrap());
        let mut proof = Evidence::open(&d).unwrap();
        let t: Ticket = proof.ticket.verify(&item.member, false).unwrap();
        let reference = item.local(t.shard, &exe).unwrap();
        let mut actual = proof
            .check(&item.member, &assignment, t.shard, None)
            .unwrap();
        compare(&actual, &reference).unwrap();
        assert!(item.local(1 - t.shard, &exe).is_err());
        assert!(item.local(t.shard, &assignment).is_err());
        assert!(
            proof
                .check(&item.member, &item.receipt, t.shard, None)
                .is_err()
        );
        actual.gradient.iter_mut().for_each(|n| *n = -*n);
        assert!(compare(&actual, &reference).is_err());
        actual.gradient = reference.gradient.clone();
        actual.delta.pop();
        assert!(compare(&actual, &reference).is_err());
        let mut raw = bytes64(&proof.stage["receipt"]).unwrap();
        raw[0] ^= 1;
        proof.stage["receipt"] = json!(STANDARD.encode(raw));
        assert!(
            proof
                .check(&item.member, &assignment, t.shard, None)
                .is_err()
        );
    }
}
