use super::*;
use std::collections::VecDeque;

struct State {
    db: Journal,
    todo: VecDeque<usize>,
    events: Vec<Value>,
}
struct Pass<'a> {
    fleet: &'a Fleet<'a>,
    input: &'a [Vec<Vec<u32>>],
    oracle: Option<&'a [Vec<u32>]>,
    epoch: usize,
    started: Instant,
    state: Mutex<State>,
}
impl Pass<'_> {
    fn lock(&self) -> io::Result<std::sync::MutexGuard<'_, State>> {
        self.state.lock().map_err(|_| reject("queue unavailable"))
    }
    fn next(&self, slot: usize, rt: &str) -> io::Result<Option<Grant>> {
        let f = self.fleet;
        f.live()?;
        let mut state = self.lock()?;
        let Some(pos) = state.todo.iter().position(|&id| {
            if id < f.members.len() || f.job.prompt == "queue01-t3e" {
                id % f.members.len() == slot
            } else {
                true
            }
        }) else {
            return Ok(None);
        };
        let id = state.todo.remove(pos).ok_or_else(|| reject("exhausted"))?;
        let epoch = self.epoch;
        let key = operation(&f.contract()?, epoch, id)?;
        let grant = Grant {
            version: 1,
            operation: key.clone(),
            generation: f.job.generation,
            epoch,
            slot,
            id,
            parent: QWEN.into(),
            input: INPUTS[id].into(),
            runtime: rt.into(),
            rows: self.input[id].clone(),
            issued_ms: clock()?,
            lease_ms: LEASE,
            offline_ms: if f.job.fault(epoch, slot, id) {
                OFFLINE
            } else {
                0
            },
        };
        grant.valid(f, epoch, slot, rt)?;
        ensure(
            state.db.read(&key, QWEN)?.is_none(),
            "operation already committed",
        )?;
        let file = format!("dispatch-{key}.json");
        ensure(
            read(f.dir, &file)?.is_none(),
            "previous dispatch needs reconciliation",
        )?;
        publish_once(
            f.dir,
            &file,
            &json!({"grant":digest(&json!(grant))?,"slot":slot}),
        )?;
        state.db.state(
            &key,
            "dispatch",
            &json!({"slot":slot,"id":id,"epoch":epoch}),
        )?;
        Ok(Some(grant))
    }
    fn finish(&self, g: &Grant, r: &Value, sent: u128) -> io::Result<Value> {
        let mut state = self.lock()?;
        self.fleet.live()?;
        g.fresh(clock()?)?;
        let matching = self
            .oracle
            .is_some_and(|o| r["result"]["tokens"] == json!(o[g.id]));
        let verify = self.started.elapsed().as_micros();
        ensure(commit(&mut state.db, g, r)?, "already counted")?;
        let done = self.started.elapsed().as_micros();
        let event = json!({"id":g.id,"slot":g.slot,"operation":g.operation,"grant":digest(&json!(g))?,"receipt":digest(r)?,
            "issue_us":sent,"verify_us":verify,"commit_us":done,"matching":matching,"timely":done<=u128::from(DEADLINE)*1000,
            "service_us":r["elapsed_us"],"tokens":r["result"]["tokens"],"peak":r["result"]["device_peak"],"sample":r["result"]["_sample"]});
        state.events.push(event);
        ack(g, r)
    }
    // Fixed sequential driver for the unchanged cohort forward. Retain the
    // same durable answer check and deadline, omit pull, leases and outbox.
    fn direct(&self, node: &mut dyn Node) -> io::Result<()> {
        let f = self.fleet;
        for (id, rows) in self.input.iter().enumerate() {
            f.live()?;
            let sent = self.started.elapsed().as_micros();
            let key = operation(&f.contract()?, self.epoch, id)?;
            let input = digest(&json!(rows))?;
            ensure(input == INPUTS[id], "wrong direct control input")?;
            let file = format!("dispatch-{key}.json");
            ensure(read(f.dir, &file)?.is_none(), "unreconciled control")?;
            publish_once(f.dir, &file, &json!({"input":input}))?;
            let result = node.call(json!({"op":"score","input":input,"rows":rows}))?;
            let verify = self.started.elapsed().as_micros();
            ensure(
                result["input"] == input
                    && result["tokens"].as_array().is_some_and(|a| {
                        a.len() == 8 && a.iter().all(|x| x.as_u64().is_some_and(|v| v < 151936))
                    }),
                "control shape",
            )?;
            let matching = self
                .oracle
                .is_some_and(|o| result["tokens"] == json!(o[id]));
            let mut s = self.lock()?;
            ensure(s.todo.pop_front() == Some(id), "control order")?;
            let record = json!({"operation":key,"parent":QWEN,"result":result});
            s.db.commit(&key, QWEN, &record)?;
            let done = self.started.elapsed().as_micros();
            s.events.push(json!({"id":id,"slot":0,"operation":key,"receipt":digest(&record)?,"issue_us":sent,"verify_us":verify,"commit_us":done,
            "matching":matching,"timely":done<=u128::from(DEADLINE)*1000,"service_us":verify-sent,"tokens":result["tokens"],"peak":result["device_peak"],"sample":result["_sample"]}));
        }
        Ok(())
    }
    fn local(&self, node: &mut dyn Node, rt: &str) -> io::Result<()> {
        if matches!(self.fleet.job.prompt.as_str(), "queue01-t0" | "queue01-ref") {
            return self.direct(node);
        }
        while let Some(g) = self.next(0, rt)? {
            let sent = self.started.elapsed().as_micros();
            let r = worker::execute(self.fleet, node, &g)?;
            self.finish(&g, &r, sent)?;
        }
        Ok(())
    }
    fn peer(&self, slot: usize, conn: &mut Option<Link>) -> io::Result<Value> {
        let f = self.fleet;
        let mut l = match conn.take() {
            Some(l) => l,
            None => f.link(slot)?,
        };
        let hello = l.receive()?;
        let start = &hello["start"];
        ensure(
            hello["ready"] == f.contract()?
                && hello["epoch"] == self.epoch
                && start["model"] == QWEN
                && start["tokenizer"] == TOKENIZER
                && start["dataset"] == QUEUE
                && start["backend"] == if f.job.apple(slot) { "MLX" } else { "CUDA" },
            "peer capability mismatch",
        )?;
        let rt = runtime(start)?;
        let mut transfers = vec![];
        let mut redeliveries = 0;
        loop {
            ensure(
                l.receive()? == json!({"pull":self.epoch,"slot":slot}),
                "invalid pull",
            )?;
            let Some(g) = self.next(slot, &rt)? else {
                l.send(json!({"end":self.epoch}))?;
                break;
            };
            let sent = self.started.elapsed().as_micros();
            l.send(json!(g))?;
            ensure(
                l.receive()? == json!({"accepted":g.operation}),
                "missing acceptance",
            )?;
            l.send(json!({"go":g.operation}))?;
            if g.offline_ms > 0 {
                transfers.push(l.traffic());
                drop(l);
                l = f.link(slot)?;
            }
            let r = l.receive()?;
            let a = self.finish(&g, &r, sent)?;
            if g.offline_ms > 0 {
                l.send(json!({"cut_before_ack":g.operation}))?;
                transfers.push(l.traffic());
                drop(l);
                l = f.link(slot)?;
                ensure(
                    l.receive()? == json!({"rebind":g.operation,"digest":digest(&r)?}),
                    "invalid recovery",
                )?;
                f.live()?;
                g.fresh(clock()?)?;
                l.send(json!({"deliver":g.operation}))?;
                let duplicate = l.receive()?;
                ensure(
                    duplicate == r && !commit(&mut self.lock()?.db, &g, &duplicate)?,
                    "conflicting recovery",
                )?;
                l.send(a)?;
                redeliveries += 1;
                let hello = l.receive()?;
                ensure(
                    hello["ready"] == f.contract()?
                        && hello["epoch"] == self.epoch
                        && runtime(&hello["start"])? == rt,
                    "changed runtime",
                )?;
            } else {
                l.send(a)?;
            }
        }
        transfers.push(l.traffic());
        *conn = Some(l);
        Ok(
            json!({"slot":slot,"traffic_cumulative":transfers,"start":start,"redeliveries":redeliveries}),
        )
    }
}

pub fn coordinate(f: &Fleet<'_>, node: &mut dyn Node) -> io::Result<Value> {
    let started = Instant::now();
    let plan = f.contract()?;
    if f.job.prompt == "queue01-pilot" {
        let rows = read(f.dir, "pilot.json")?.ok_or_else(|| reject("pilot required"))?;
        let input = digest(&rows)?;
        ensure(
            input == "cf484cc29cb0ba2d676760179477b9daef5c46940dd34ef14f7bba025f8035a0",
            "pilot mismatch",
        )?;
        let init = start(f, node, 0)?;
        let reply = node.call(json!({"op":"score","rows":rows,"input":input}))?;
        ensure(
            reply["input"] == input && reply["tokens"].as_array().is_some_and(|a| a.len() == 4),
            "pilot response",
        )?;
        node.call(json!({"op":"stop"}))?;
        return Ok(
            json!({"pilot":true,"start":init,"reply":reply,"elapsed_us":started.elapsed().as_micros()}),
        );
    }
    let raw = kvalah_storage::Directory::open(f.dir)
        .and_then(|d| d.read("queue.json", 256 << 10))
        .map_err(io::Error::other)?
        .ok_or_else(|| reject("missing queue"))?;
    ensure(hash(&raw) == QUEUE, "wrong inputs")?;
    let input: Vec<Vec<Vec<u32>>> = serde_json::from_slice(&raw)?;
    ensure(
        input.len() == COUNT && input.iter().all(|v| rows_ok(v)),
        "invalid inputs",
    )?;
    let reference = f.job.prompt == "queue01-ref";
    let oracle: Option<Vec<Vec<u32>>> = if reference {
        None
    } else {
        let x = read(f.dir, "reference.json")?.ok_or_else(|| reject("missing reference"))?;
        ensure(
            digest(&x)? == "80a9486c779b413f14a697b7f28b3b251e3604d0b72c5c6790967c475165108d",
            "reference digest",
        )?;
        let expected: Vec<Vec<u32>> = serde_json::from_value(x)?;
        ensure(
            expected.len() == COUNT
                && expected
                    .iter()
                    .all(|v| v.len() == 8 && v.iter().all(|n| *n < 151936)),
            "reference shape",
        )?;
        Some(expected)
    };
    let mut links: Vec<Option<Link>> = (1..f.members.len()).map(|_| None).collect();
    let mut epochs = vec![];
    let mut init = Value::Null;
    for epoch in 0..if reference { 1 } else { 2 } {
        let at = if epoch == 0 { started } else { Instant::now() };
        let pass = Pass {
            fleet: f,
            input: &input,
            oracle: oracle.as_deref(),
            epoch,
            started: at,
            state: Mutex::new(State {
                todo: (0..COUNT).collect(),
                events: vec![],
                db: Journal::open(&f.dir.join("queue.sqlite"))?,
            }),
        };
        let peers = std::thread::scope(|scope| {
            let p = &pass;
            let handles = links
                .iter_mut()
                .enumerate()
                .map(|(i, c)| scope.spawn(move || p.peer(i + 1, c)))
                .collect::<Vec<_>>();
            if epoch == 0 {
                init = start(f, node, 0)?;
            }
            pass.local(node, &runtime(&init)?)?;
            handles
                .into_iter()
                .map(|h| h.join().map_err(|_| reject("peer thread"))?)
                .collect::<io::Result<Vec<_>>>()
        })?;
        let state = pass.lock()?;
        ensure(
            state.todo.is_empty() && state.events.len() == COUNT,
            "incomplete pass",
        )?;
        epochs.push(json!({"epoch":epoch,"peers":peers,"events":state.events,"ack_us":at.elapsed().as_micros()}));
    }
    node.call(json!({"op":"stop"}))?;
    for (i, conn) in links.iter_mut().enumerate() {
        ensure(
            conn.as_mut()
                .ok_or_else(|| reject("missing peer"))?
                .receive()?
                == json!({"drained":i+1}),
            "peer not quiescent",
        )?;
    }
    Ok(
        json!({"contract":plan,"start":init,"passes":epochs,"reference":digest(&json!(oracle))?,"drained_us":started.elapsed().as_micros()}),
    )
}
