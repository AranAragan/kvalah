//! Only the co-resident numerical child can send these frames. They never
//! enter Link, the signed stage log, or the coordinator's training journal.
use super::*;
use kvalah_coordinator::paired::engine01::adam::{Adam, BYTES, bytes};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Gradient {
    adam_v1: u32,
    seq: u32,
    round: u32,
    shard: u32,
    parent: String,
    gradient: String,
}

fn digest(v: &[u8]) -> String {
    Sha256::digest(v)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

pub(super) struct Exchange {
    adam: Adam,
    audit: kvalah_coordinator::paired::cohort::audit::Chain,
    parent: String,
    count: u32,
    round: u32,
    shard: u32,
    seq: u32,
}
impl Exchange {
    pub(super) fn begin(q: &Value, seq: u32) -> io::Result<Self> {
        let round = q["round"]
            .as_u64()
            .filter(|v| *v < 12)
            .ok_or_else(invalid)? as u32;
        let shard = q["shard"].as_u64().filter(|v| *v < 3).ok_or_else(invalid)? as u32;
        if q["optimizer"] != "adam-v1" || q["seed"] != 39017 {
            return Err(invalid());
        }
        let (data, count) = match q["op"].as_str() {
            Some("probe") if round == 0 && shard == 0 => (vec![0; BYTES], 1),
            Some("fit") if q["steps"] == json!([4, 4, 4]) && q["k"] == 4 => {
                let data = STANDARD
                    .decode(q["delta"].as_str().ok_or_else(invalid)?)
                    .map_err(|_| invalid())?;
                if q["parent"] != digest(&data) {
                    return Err(invalid());
                }
                (data, 4)
            }
            _ => return Err(invalid()),
        };
        let parent = digest(&data);
        Ok(Self {
            adam: Adam::new(&data, &parent)?,
            audit: kvalah_coordinator::paired::cohort::audit::Chain::start(&data, &parent)?,
            parent,
            count,
            round,
            shard,
            seq,
        })
    }
    pub(super) fn run(
        mut self,
        monitor: &mut Monitor,
        rx: &Receiver<Vec<u8>>,
        tx: &mut impl Write,
    ) -> io::Result<(Value, Value, Vec<String>)> {
        let mut log = Vec::new();
        let mut local = Vec::new();
        let mut child = String::new();
        for i in 1..=self.count {
            let frame = monitor.receive(rx)?;
            let at = Instant::now();
            let g: Gradient = serde_json::from_slice(&frame)?;
            if g.seq != self.seq
                || g.adam_v1 != i
                || g.parent != self.parent
                || g.round != self.round
                || g.shard != self.shard
                || g.gradient.len() != BYTES.div_ceil(3) * 4
            {
                return Err(invalid());
            }
            let gradient = STANDARD.decode(&g.gradient).map_err(|_| invalid())?;
            if self.count > 1 {
                local.push(g.gradient);
            }
            let start = Instant::now();
            self.adam.step(i, &gradient)?;
            let us = start.elapsed().as_micros();
            let (b, m, v) = self.adam.state();
            let updated = bytes(b);
            child = digest(&updated);
            let moments = [digest(&bytes(m)), digest(&bytes(v))];
            let checked = self
                .audit
                .verify(i, &gradient, &child, [&moments[0], &moments[1]])?;
            let mut line = serde_json::to_vec(
                &json!({"step":i,"seq":self.seq,"child":child,"b":STANDARD.encode(&updated)}),
            )?;
            line.push(b'\n');
            tx.write_all(&line)?;
            tx.flush()?;
            log.push(json!({"step":i,"gradient_sha256":digest(&gradient),"norm":checked.before,"clipped_norm":checked.after,"child":child,"moments":moments,"in_bytes":frame.len(),"out_bytes":line.len(),"math_us":us,"service_us":at.elapsed().as_micros()}));
        }
        let frame = monitor.receive(rx)?;
        let v: Value = serde_json::from_slice(&frame)?;
        let r = &v["result"];
        if r["child"] != child || r.get("engine").is_some() || r["step"] != self.count {
            return Err(invalid());
        }
        Ok((v, json!(log), local))
    }
}
