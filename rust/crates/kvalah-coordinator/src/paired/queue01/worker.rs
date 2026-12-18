use super::*;

pub(super) fn execute(f: &Fleet<'_>, node: &mut dyn Node, g: &Grant) -> io::Result<Value> {
    f.live()?;
    g.fresh(clock()?)?;
    let id = &g.operation;
    let key = format!("out-{id}.json");
    if let Some(receipt) = read(f.dir, &key)? {
        check_answer(g, &receipt)?;
        return Ok(receipt);
    }
    g.dispatchable(clock()?)?;
    let fence = format!("busy-{id}.json");
    ensure(
        read(f.dir, &fence)?.is_none(),
        "uncertain previous dispatch",
    )?;
    publish_once(
        f.dir,
        &fence,
        &json!({"grant":digest(&json!(g))?,"pid":std::process::id()}),
    )?;
    let begin = Instant::now();
    let start_ms = clock()?;
    g.dispatchable(start_ms)?;
    f.live()?;
    let result = node.call(json!({"op":"score","rows":g.rows,"input":g.input}))?;
    let receipt = json!({"operation":id,"parent":g.parent,"grant":digest(&json!(g))?,"result":result,
        "start_ms":start_ms,"end_ms":clock()?,"elapsed_us":begin.elapsed().as_micros()});
    check_answer(g, &receipt)?;
    publish_once(f.dir, &key, &receipt)?;
    f.live()?;
    let end_ms = clock()?;
    ensure(
        end_ms >= start_ms
            && receipt["end_ms"]
                .as_u64()
                .is_some_and(|v| v >= start_ms && v <= end_ms),
        "clock rollback",
    )?;
    g.fresh(end_ms)?;
    Ok(receipt)
}

fn resume(f: &Fleet<'_>, slot: usize, link: &mut Link, pending: &Value) -> io::Result<()> {
    let g: Grant = serde_json::from_value(pending["grant"].clone())?;
    g.valid(f, 1, slot, &runtime(&pending["start"])?)?;
    ensure(f.job.fault(1, slot, g.id), "unexpected offline work")?;
    let r = read(f.dir, &format!("out-{}.json", g.operation))?
        .ok_or_else(|| reject("missing outbox"))?;
    check_answer(&g, &r)?;
    // No further computation is allowed until the new TLS session reconciles
    // the sealed operation with the origin. Never reuse an old session grant.
    link.send(json!({"rebind":g.operation,"digest":digest(&r)?}))?;
    ensure(
        link.receive()? == json!({"deliver":g.operation}),
        "stale delivery",
    )?;
    f.live()?;
    g.fresh(clock()?)?;
    link.send(r.clone())?;
    ensure(link.receive()? == ack(&g, &r)?, "conflicting redelivery")?;
    publish_once(f.dir, "reconciled.json", &ack(&g, &r)?)
}

pub fn serve(f: &Fleet<'_>, slot: usize, node: &mut dyn Node) -> io::Result<Value> {
    let plan = f.contract()?;
    ensure(slot > 0 && slot < f.members.len(), "not a worker")?;
    f.live()?;
    let pending = read(f.dir, "pending.json")?;
    ensure(
        read(f.dir, "reconciled.json")?.is_none(),
        "completed recovery",
    )?;
    let mut link = f.link(slot)?;
    let first = if let Some(p) = pending {
        resume(f, slot, &mut link, &p)?;
        1
    } else {
        0
    };
    let start = start(f, node, slot)?;
    let rt = runtime(&start)?;
    for epoch in first..2 {
        link.send(json!({"ready":plan,"epoch":epoch,"start":start}))?;
        for _ in 0..=COUNT {
            link.send(json!({"pull":epoch,"slot":slot}))?;
            let v = link.receive()?;
            if v == json!({"end":epoch}) {
                break;
            }
            let g: Grant = serde_json::from_value(v)?;
            g.valid(f, epoch, slot, &rt)?;
            let file = format!("grant-{}.json", g.operation);
            ensure(read(f.dir, &file)?.is_none(), "replayed execution grant")?;
            publish_once(f.dir, &file, &json!(g))?;
            link.send(json!({"accepted":g.operation}))?;
            ensure(
                link.receive()? == json!({"go":g.operation}),
                "missing dispatch",
            )?;
            g.dispatchable(clock()?)?;
            if g.offline_ms != 0 {
                let unplugged = Instant::now();
                drop(link);
                let r = execute(f, node, &g)?;
                let elapsed = unplugged.elapsed().as_micros();
                ensure(
                    elapsed < u128::from(g.offline_ms) * 1000,
                    "autonomy expired",
                )?;
                let mut link = f.link(slot)?;
                link.send(r.clone())?;
                // The fault profile interrupts only this transport, after durable
                // commit and before ACK. Exit cleanly, preserving the outbox.
                ensure(
                    link.receive()? == json!({"cut_before_ack":g.operation}),
                    "unexpected interruption",
                )?;
                drop(link);
                node.call(json!({"op":"stop"}))?;
                publish_once(
                    f.dir,
                    "pending.json",
                    &json!({"grant":g,"start":start,"offline_us":elapsed}),
                )?;
                return Ok(json!({"pending_reconciliation":g.operation,"offline_us":elapsed}));
            }
            let result = execute(f, node, &g)?;
            link.send(result.clone())?;
            let a = ack(&g, &result)?;
            ensure(link.receive()? == a, "acknowledgement mismatch")?;
            publish_once(f.dir, &format!("ack-{}.json", g.operation), &a)?;
        }
    }
    node.call(json!({"op":"stop"}))?;
    link.send(json!({"drained":slot}))?;
    Ok(json!({"start":start,"traffic":link.traffic(),"restarted":first>0}))
}
