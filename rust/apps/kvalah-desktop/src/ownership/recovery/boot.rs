//! An offline lab witness can establish a kernel lifetime boundary even when
//! the original Windows job handle was lost. Normal launches, production builds
//! and binaries without the independent controller's pinned transcript fail closed.
//! This is an administrative trust boundary, not a remote attestation scheme.
use super::{Domain, Fence, Phase, Workload, invalid, io, resume, transition};
use serde::Deserialize;
use sha2::{Digest, Sha256};

fn hash(v: &[u8]) -> String {
    use std::fmt::Write;
    Sha256::digest(v)
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            write!(&mut s, "{b:02x}").expect("write string");
            s
        })
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    schema: String,
    host_pool: String,
    record: String,
    ledger: String,
    operation: String,
    generation: u64,
    owner: Workload,
    phase: Phase,
    supervised: bool,
    crash: bool,
    received: bool,
    pending: bool,
    transfer: bool,
    get_tick_count64_ms: [u64; 2],
    time_ns: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Boot {
    #[serde(rename = "boot_ms")]
    epoch: u64,
    #[serde(rename = "event12_ms")]
    start: u64,
    #[serde(rename = "event27_ms")]
    kind_at: u64,
    boot_type: u32,
    #[serde(rename = "both_births_preboot")]
    old_tree: bool,
    #[serde(rename = "managed_process_count")]
    processes: u32,
    generation: u64,
    owner: Workload,
    phase: Phase,
    supervised: bool,
    #[serde(rename = "operation_receipt")]
    receipt: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    before: Observation,
    after: Observation,
    system: Boot,
}
fn parse(bytes: &[u8], pin: Option<&str>) -> io::Result<Evidence> {
    if bytes.len() > 8192 || Some(hash(bytes).as_str()) != pin {
        return Err(invalid());
    }
    serde_json::from_slice(bytes).map_err(|_| invalid())
}
fn start_ms(time: u64) -> io::Result<u64> {
    (time / 10_000)
        .checked_sub(11_644_473_600_000)
        .ok_or_else(invalid)
}
fn verify(dir: &Domain, f: &Fence, ev: &Evidence, now: u64, uptime: u64) -> io::Result<u64> {
    let op = f.recovery.as_ref().ok_or_else(invalid)?;
    op.validate(dir, f)?;
    let t = op.tree.as_ref().ok_or_else(invalid)?;
    if op.phase != Phase::Running
        || op.crash_ms.is_some()
        || op.generation != f.generation
        || f.worker_lanes.is_none_or(|x| x.transfer.is_some())
        || t.session == [0; 16]
        || t.root.0 == 0
        || t.supervisor.0 == 0
        || t.root.0 == t.supervisor.0
        || t.root.1 < t.supervisor.1
        || start_ms(t.root.1)? > op.started
        || start_ms(t.supervisor.1)? == 0
    {
        return Err(invalid());
    }
    let file = |name: &str, limit| {
        dir.read(name, limit)
            .map_err(|_| invalid())?
            .ok_or_else(invalid)
    };
    let pool = file("pool-id", 32)?;
    let fence = file("resource-ownership.json", 4096)?;
    let ledger = file("compute-budget-v1.json", 65536)?;
    if pool.len() != 32 {
        return Err(invalid());
    }
    let state: serde_json::Value = serde_json::from_slice(&ledger)?;
    if !state["pending"].is_null()
        || (!state["worker_receipt"].is_null()
            && state["worker_receipt"][0]
                .as_u64()
                .is_none_or(|g| g >= op.generation))
    {
        return Err(invalid());
    }
    let (a, b, os) = (&ev.before, &ev.after, &ev.system);
    for o in [a, b] {
        let [lo, hi] = o.get_tick_count64_ms;
        if o.schema != "read-only-witness-v1"
            || o.host_pool != hash(&pool)
            || o.record != hash(&fence)
            || o.ledger != hash(&ledger)
            || o.operation != hash(&op.operation)
            || o.owner != op.workload
            || o.generation != op.generation
            || o.phase != op.phase
            || !o.supervised
            || o.crash
            || o.received
            || o.pending
            || o.transfer
            || lo == 0
            || hi < lo
            || hi - lo >= 1000
        {
            return Err(invalid());
        }
    }
    let before = a.time_ns / 1_000_000;
    let after = b.time_ns / 1_000_000;
    let [first, _] = a.get_tick_count64_ms;
    let [last, end] = b.get_tick_count64_ms;
    // The operator's evidence has to span a full kernel boot. Rechecking
    // wall time alone, resuming from sleep or recycling a PID cannot pass.
    if os.generation != op.generation
        || os.owner != op.workload
        || os.phase != op.phase
        || os.receipt
        || !os.supervised
        || !os.old_tree
        || os.processes != 0
        || os.boot_type != 0
        || os.epoch.abs_diff(os.start) > 10_000
        || os.start.abs_diff(os.kind_at) > 10_000
        || op.started >= before
        || before >= os.epoch
        || before >= os.start
        || before >= os.kind_at
        || after <= os.start
        || after <= os.kind_at
        || after <= os.epoch
        || now < after
        || first <= end
        || uptime < end
        || after
            .checked_sub(last)
            .is_none_or(|x| x.abs_diff(os.epoch) > 10_000)
        || now
            .checked_sub(uptime)
            .is_none_or(|x| x.abs_diff(os.epoch) > 10_000)
    {
        return Err(invalid());
    }
    // Charge conservatively through the proven end of the old kernel.
    Ok(os.epoch.max(os.start).max(os.kind_at) - op.started)
}
fn settle(
    dir: &Domain,
    f: &mut Fence,
    ev: &Evidence,
    now: u64,
    uptime: u64,
    apply: bool,
) -> io::Result<u64> {
    let charge = verify(dir, f, ev, now, uptime)?;
    if apply {
        f.recovery.as_mut().ok_or_else(invalid)?.crash_ms = Some(charge);
        transition(dir, f, Phase::Reconciled)?;
        resume(dir, f)?;
    }
    Ok(charge)
}
#[cfg(all(windows, debug_assertions))]
pub(crate) fn command(path: &std::path::Path, apply: bool) -> io::Result<()> {
    use super::super::{Directory, load};
    use std::io::Read;
    if std::env::var_os("KVALAH_LAB_AUTHORITY_DIR").is_none() {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    io::stdin().take(8193).read_to_end(&mut bytes)?;
    let evidence = parse(&bytes, option_env!("KVALAH_LAB_BOOT_TRANSCRIPT_SHA256"))?;
    let profile = Directory::open(path).map_err(io::Error::other)?;
    if profile
        .read("host-binding-v1.json", 512)
        .map_err(io::Error::other)?
        .is_none()
    {
        return Err(invalid());
    }
    let dir = Domain::open(profile)?;
    let lock = dir.lock_file(".resource-lock").map_err(io::Error::other)?;
    lock.try_lock().map_err(|_| invalid())?;
    let mut f = load(&dir)?;
    let generation = f.generation;
    let charge = settle(
        &dir,
        &mut f,
        &evidence,
        super::budget::now()?,
        kvalah_platform::kernel_uptime_ms(),
        apply,
    )?;
    if apply {
        let check = load(&dir)?;
        if check.generation != generation
            || check.recovered_generation != Some(generation)
            || check.owner.is_some()
            || check.worker_lanes.is_some()
            || check.recovery.is_some()
        {
            return Err(invalid());
        }
    }
    println!(
        "{}",
        serde_json::json!({"reconciled":apply,"generation":generation,"boot_boundary":true,"upper_charge_ms":charge,"commits_asserted":0})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{Tree, budget};
    use super::*;
    use crate::ownership::{WorkerOwnership, load, write};
    use kvalah_storage::Directory;
    use kvalah_worker::ExecutionPermit;
    use serde_json::json;
    #[test]
    fn offline_witness_rejects_mismatch_and_settles_once() {
        let tmp = kvalah_platform::private_tempdir().unwrap();
        let p = tmp.path();
        let owner = WorkerOwnership::with_source(p.into(), Some("test".into()));
        let mut grant = owner.take(Workload::Training).unwrap();
        grant.before_dispatch().unwrap();
        drop(grant);
        drop(owner);
        let dir = Domain::open(Directory::open(p).unwrap()).unwrap();
        let mut f = load(&dir).unwrap();
        let op = f.recovery.as_mut().unwrap();
        let time = op.started;
        let ticks = (time + 11_644_473_600_000) * 10_000;
        op.tree = Some(Tree {
            session: [1; 16],
            root: (7, ticks),
            supervisor: (4, ticks - 1_000),
        });
        let id = hash(&op.operation);
        write(&dir, &f).unwrap();
        let digest = |file: &str| hash(&dir.read(file, 65536).unwrap().unwrap());
        let pre = json!({"schema":"read-only-witness-v1","owner":"training","phase":"running",
            "supervised":true,"transfer":false,"crash":false,"received":false,"pending":false,
            "host_pool":digest("pool-id"),"ledger":digest("compute-budget-v1.json"),
            "record":digest("resource-ownership.json"),"operation":id,"generation":f.generation,
            "get_tick_count64_ms":[130000,130001],"time_ns":(time+50_000)*1_000_000});
        let mut post = pre.clone();
        post["get_tick_count64_ms"] = json!([30000, 30001]);
        post["time_ns"] = json!((time + 110_000) * 1_000_000);
        let data = json!({"before":pre,"after":post,"system":{
           "generation":f.generation,"owner":"training","phase":"running","supervised":true,
           "operation_receipt":false,"managed_process_count":0,"both_births_preboot":true,
           "boot_ms":time+80000,"event27_ms":time+80011,"event12_ms":time+80010,"bootType":0
        }});
        let bytes = serde_json::to_vec(&data).unwrap();
        assert!(parse(&bytes, None).is_err());
        assert!(parse(&bytes, Some(&hash(b"tampered"))).is_err());
        let ev = parse(&bytes, Some(&hash(&bytes))).unwrap();
        let now = time + 150000;
        assert!(verify(&dir, &f, &ev, now, 1).is_err());
        assert!(resume(&dir, &mut f).is_err());
        for (area, key, value) in [
            ("before", "record", json!("different")),
            ("after", "generation", json!(0)),
            ("after", "operation", json!("another")),
            ("after", "host_pool", json!("another")),
            ("before", "ledger", json!("different")),
            ("before", "pending", json!(true)),
            ("after", "transfer", json!(true)),
            ("before", "get_tick_count64_ms", json!([2000, 2001])),
            ("system", "managed_process_count", json!(1)),
            ("system", "event12_ms", json!(1)),
            ("system", "bootType", json!(1)),
            ("system", "boot_ms", json!(time - 10)),
        ] {
            let mut fixture = data.clone();
            fixture[area][key] = value;
            let bad = serde_json::from_value(fixture).unwrap();
            assert!(settle(&dir, &mut f, &bad, now, 70000, true).is_err());
            assert_eq!(digest("resource-ownership.json"), ev.before.record);
            assert_eq!(digest("compute-budget-v1.json"), ev.before.ledger);
        }
        let charge = settle(&dir, &mut f, &ev, now, 70000, false).unwrap();
        assert_eq!(charge, 80011);
        assert!(load(&dir).unwrap().owner.is_some());
        assert_eq!(digest("compute-budget-v1.json"), ev.before.ledger);
        assert_eq!(charge, settle(&dir, &mut f, &ev, now, 70000, true).unwrap());
        let mut g = load(&dir).unwrap();
        assert!(g.owner.is_none() && g.recovery.is_none() && g.worker_lanes.is_none());
        let ledger = digest("compute-budget-v1.json");
        assert_ne!(ledger, ev.before.ledger);
        assert!(settle(&dir, &mut g, &ev, now, 70000, true).is_err());
        assert_eq!(digest("compute-budget-v1.json"), ledger);
        let state: serde_json::Value =
            serde_json::from_slice(&dir.read("compute-budget-v1.json", 65536).unwrap().unwrap())
                .unwrap();
        assert_eq!(state["provider_ms"], charge);
        assert_eq!(state["worker_receipt"][0], g.generation);
        assert!(budget::now().is_ok());
    }
}
