//! Read-only delivery retry. A fresh channel cannot change the prior decision.
use super::*;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Replay {
    binding: String,
    generation: u64,
    job: String,
    grant: String,
    receipt: String,
    sender: String,
    receiver: String,
}

impl Context<'_> {
    pub(super) fn reconcile(&self, g: &Grant, ready: &Ready, ack: &str) -> io::Result<(u64, u64)> {
        self.active(g.deadline)?;
        self.trace.event("reconcile");
        let raw = required(self.d, &self.label("delivered.json"))?;
        let r = &self.registration;
        let saved: Signed = serde_json::from_slice(&raw)?;
        let verified: Ready = saved.verify(&g.recipient, true)?;
        check(
            lab::digest(&raw) == ack
                && encode(ready)? == encode(&verified)?
                && verified.job == g.job
                && verified.generation == g.worker_generation
                && verified.checked == g.layouts,
        )?;
        let mut channel = self.connect()?;
        let binding = lab::digest(&channel.binding());
        check(binding != ready.binding)?;
        let proof = Replay {
            binding,
            generation: g.worker_generation,
            job: g.job.clone(),
            grant: ready.grant.clone(),
            receipt: ack.into(),
            sender: g.recipient.clone(),
            receiver: g.issuer.clone(),
        };
        self.active(g.deadline)?;
        if r.coordinator {
            let challenge: Signed = recv(&mut channel)?;
            let request: Replay = challenge.verify(&g.recipient, true)?;
            check(encode(&request)? == encode(&proof)?)?;
            let retry: Signed = recv(&mut channel)?;
            check(encode(&retry)? == raw)?;
            self.active(g.deadline)?;
            self.save("replay.json", &challenge)?;
            send(&mut channel, &ack)?;
        } else {
            let challenge = self.sign(&proof)?;
            self.save("replay.json", &challenge)?;
            send(&mut channel, &challenge)?;
            send(&mut channel, &saved)?;
            check(recv::<String>(&mut channel)? == ack)?;
        }
        self.active(g.deadline)?;
        self.trace.event("previous_decision");
        Ok(channel.traffic())
    }
}
