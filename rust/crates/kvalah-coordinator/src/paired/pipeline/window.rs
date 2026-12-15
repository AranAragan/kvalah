//! An authenticated pair has exactly two bounded KV slots. A decode result
//! advances only the pending slot. A cleared slot cannot be reused.
use super::*;

#[derive(Default)]
struct Lane {
    id: String,
    offset: u64,
    steps: u64,
    terminal: bool,
    cleared: bool,
}

#[derive(Default)]
pub(in crate::paired) struct Window {
    lanes: [Lane; 2],
    pending: Option<(usize, u64)>,
}

impl Window {
    pub(in crate::paired) fn check(&mut self, job: &Job, req: &Value) -> io::Result<()> {
        let slot = num(req, "slot")?;
        ensure(slot < 2 && self.pending.is_none(), "KV slot busy or absent")?;
        let i = slot as usize;
        let id = string(req, "cache_id")?;
        let other = &self.lanes[1 - i];
        let lane = &self.lanes[i];
        ensure(
            !lane.cleared
                && id.len() == 64
                && id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                && (lane.id.is_empty() || lane.id == id)
                && other.id != id
                && (i == 0 || other.cleared || (job.task == "isolate-3b" && other.steps != 0)),
            "stale or foreign KV slot",
        )?;
        let next = match string(req, "op")? {
            "clear" if lane.terminal => 0,
            "decode" if !lane.terminal => {
                let count = num(req, "count")?;
                let prefill = lane.steps == 0;
                let sample_prefill = job.task == "sample-3b" && prefill;
                let prompt_ok = if sample_prefill {
                    valid_ids(&req["prompt_ids"], count, 131072)
                } else {
                    req["prompt_ids"].is_null()
                };
                ensure(
                    (1..=128).contains(&count)
                        && lane.offset + count <= if job.task == "isolate-3b" { 128 } else { 256 }
                        && (prefill || count == 1)
                        && lane.steps < job.limit
                        && req["offset"] == lane.offset
                        && req["width"] == dimensions(job).width
                        && req["diagnostic"] == diagnostic(job, i)
                        && req["sampling"] == sampling(job)
                        && prompt_ok,
                    "decode outside enrolled contract",
                )?;
                lane.offset + count
            }
            _ => return Err(reject("unexpected decode transition")),
        };
        self.lanes[i].id = id.to_owned();
        self.pending = Some((i, next));
        Ok(())
    }

    pub(in crate::paired) fn applied(
        &mut self,
        op: &str,
        res: &Value,
        job: &Job,
    ) -> io::Result<()> {
        let (i, next) = self.pending.ok_or_else(|| reject("no pending decode"))?;
        let lane = &mut self.lanes[i];
        ensure(
            res["slot"] == i && res["cache_id"] == lane.id && res["offset"] == next,
            "KV response does not match request",
        )?;
        match op {
            "clear" if next == 0 && res["kv_bytes"] == 0 => lane.cleared = true,
            "decode" if next != 0 => {
                let token = num(res, "token")?;
                let dim = dimensions(job);
                ensure(token < dim.vocab, "decoder token out of range")?;
                lane.offset = next;
                lane.steps += 1;
                lane.terminal = lane.steps == job.limit || token == dim.eos;
            }
            _ => return Err(reject("wrong decode response")),
        }
        self.pending = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn job() -> Job {
        Job {
            task: "isolate-3b".into(),
            seed: 39017,
            experiment: "decode".into(),
            prompt: "France\nSpain".into(),
            generation: 1,
            limit: 3,
        }
    }
    fn request(i: usize, n: u64) -> Value {
        json!({"op":"decode","slot":i,"offset":0,"count":n,"width":3072,
            "diagnostic":false,"sampling":"greedy","cache_id":format!("{i:064x}")})
    }
    #[test]
    fn interleaved_prefills_are_independent_and_cannot_reopen() {
        let mut window = Window::default();
        let job = job();
        let mut a = request(0, 7);
        let b = request(1, 4);
        assert!(window.check(&job, &b).is_err());
        window.check(&job, &a).unwrap();
        assert!(window.check(&job, &a).is_err());
        let reply = |i: usize, offset, token| {
            json!({"slot":i,"cache_id":format!("{i:064x}"),
            "offset":offset,"token":token})
        };
        assert!(window.applied("decode", &reply(1, 7, 42), &job).is_err());
        window.applied("decode", &reply(0, 7, 42), &job).unwrap();
        assert!(window.check(&job, &a).is_err());
        let mut alias = b.clone();
        alias["cache_id"] = a["cache_id"].clone();
        assert!(window.check(&job, &alias).is_err());
        window.check(&job, &b).unwrap();
        window.applied("decode", &reply(1, 4, 2), &job).unwrap();
        let clear = json!({"op":"clear","slot":1,"cache_id":b["cache_id"]});
        window.check(&job, &clear).unwrap();
        let cleared = json!({"slot":1,"cache_id":b["cache_id"],"kv_bytes":0,"offset":0});
        window.applied("clear", &cleared, &job).unwrap();
        assert!(window.check(&job, &b).is_err());
        a["count"] = json!(1);
        a["offset"] = json!(4);
        assert!(window.check(&job, &a).is_err());
        a["offset"] = json!(7);
        window.check(&job, &a).unwrap();
        window.applied("decode", &reply(0, 8, 2), &job).unwrap();
    }
    #[test]
    fn adaptive_requests_cannot_change_sampling_policy() {
        let mut job = job();
        job.task = "sample-3b".into();
        let mut q = request(0, 2);
        let mut window = Window::default();
        q["diagnostic"] = json!(true);
        assert!(window.check(&job, &q).is_err());
        q["sampling"] = sampling(&job);
        assert!(window.check(&job, &q).is_err());
        q["prompt_ids"] = json!([1, 3]);
        window.check(&job, &q).unwrap();
    }
}
