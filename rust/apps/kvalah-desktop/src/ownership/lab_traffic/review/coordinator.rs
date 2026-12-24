//! Replay MSI's one aggregate reservation and each provider-facing settlement.
use super::{
    Directory, LedgerWrite, RECORD_LIMIT, Role, invalid, member, raw_book, replay_write, sha256,
};
use kvalah_memory_lab::{
    campaign_evidence::Anchors, planned_wire_window, traffic_evidence::Transcript,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io};

const PEERS: [Role; 3] = [Role::Rog, Role::Mac, Role::S21];

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pins {
    reservation_sha256: String,
    settlement_sha256: BTreeMap<Role, String>,
}

pub(crate) fn collect_pins(directory: &Directory) -> io::Result<Pins> {
    let pin = |name: &str| {
        Ok::<_, io::Error>(sha256(&member(directory, name, RECORD_LIMIT)?).to_string())
    };
    Ok(Pins {
        reservation_sha256: pin("quota-reserved.json")?,
        settlement_sha256: PEERS
            .into_iter()
            .map(|role| Ok((role, pin(&format!("quota-settled-{}.json", role.name()))?)))
            .collect::<io::Result<_>>()?,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reserved {
    schema: u8,
    role: Role,
    generation: String,
    desktop_sha256: String,
    route: String,
    available: u64,
    requests: Vec<(String, u64)>,
    write: LedgerWrite,
    reserved_observed_qpc_ns: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settled {
    schema: u8,
    role: Role,
    generation: String,
    desktop_sha256: String,
    route: String,
    run: String,
    operation: String,
    reserved: u64,
    receiver_attempted: bool,
    rx: u64,
    tx: u64,
    write: LedgerWrite,
    receiver_drained_observed_qpc_ns: Option<String>,
    settled_observed_qpc_ns: Option<String>,
}

#[derive(Serialize)]
struct Timing {
    reserved_observed_qpc_ns: String,
    receiver_drained_observed_qpc_ns: Option<String>,
    settled_observed_qpc_ns: String,
}

#[derive(Serialize)]
pub(crate) struct CoordinatorCharge {
    local_day: u32,
    pub(crate) reserved_bytes: u64,
    pub(crate) charged_bytes: u64,
    returned_bytes: u64,
    receiver_tls_rx: u64,
    receiver_tls_tx: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    timing: Option<Timing>,
}

impl CoordinatorCharge {
    pub(crate) fn drained_and_settled(&self) -> io::Result<(u64, u64)> {
        let timing = self
            .timing
            .as_ref()
            .ok_or_else(|| invalid("native coordinator timing is missing"))?;
        let drained = timing
            .receiver_drained_observed_qpc_ns
            .as_deref()
            .ok_or_else(|| invalid("provider receiver drain was not observed"))?;
        Ok((qpc(drained)?, qpc(&timing.settled_observed_qpc_ns)?))
    }
}

fn pinned<T: serde::de::DeserializeOwned>(dir: &Directory, name: &str, pin: &str) -> io::Result<T> {
    let raw = member(dir, name, RECORD_LIMIT)?;
    if sha256(&raw).to_string() != *pin {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("quota primary digest differs ({name})"),
        ));
    }
    Ok(serde_json::from_slice(&raw)?)
}

fn qpc(raw: &str) -> io::Result<u64> {
    raw.parse::<u64>()
        .ok()
        .filter(|at| *at > 0 && at.to_string() == raw)
        .ok_or_else(|| invalid("coordinator quota QPC timestamp is invalid"))
}

fn verify_reserve(reserve: &Reserved, requests: &[(String, u64)]) -> io::Result<Option<u64>> {
    if reserve.role != Role::Msi
        || reserve.requests != requests
        || reserve.write.pid == 0
        || reserve.write.day == 0
    {
        return Err(invalid(
            "coordinator reservation does not cover the exact peer plan",
        ));
    }
    let charges: Vec<_> = requests.iter().map(|(key, n)| (key.as_str(), *n)).collect();
    replay_write(&reserve.write, |ledger| {
        ledger.reserve_exact(reserve.available, &charges)
    })?;
    match (reserve.schema, reserve.reserved_observed_qpc_ns.as_deref()) {
        (1, None) => Ok(None),
        (2, Some(time)) => qpc(time).map(Some),
        _ => Err(invalid(
            "coordinator quota reservation clock does not match its schema",
        )),
    }
}

pub(crate) fn replay_reservation(raw: &[u8]) -> io::Result<()> {
    let reserve: Reserved = serde_json::from_slice(raw)?;
    verify_reserve(&reserve, &reserve.requests)?;
    Ok(())
}

fn verify_timing(
    reserve: &Reserved,
    settled: &Settled,
    previous_qpc: Option<u64>,
) -> io::Result<Option<Timing>> {
    let drained = settled.receiver_drained_observed_qpc_ns.as_deref();
    let persisted = settled.settled_observed_qpc_ns.as_deref();
    match (reserve.schema, previous_qpc, persisted) {
        (1, None, None) if drained.is_none() => Ok(None),
        (2, Some(previous), Some(persisted)) => {
            let terminal = qpc(persisted)?;
            if settled.receiver_attempted != drained.is_some()
                || !(previous..=terminal)
                    .contains(&drained.map(qpc).transpose()?.unwrap_or(terminal))
            {
                return Err(invalid(
                    "quota settlement precedes the prior write or receiver drain",
                ));
            }
            Ok(Some(Timing {
                reserved_observed_qpc_ns: reserve
                    .reserved_observed_qpc_ns
                    .clone()
                    .ok_or_else(|| invalid("native quota reservation clock is missing"))?,
                receiver_drained_observed_qpc_ns: drained.map(str::to_owned),
                settled_observed_qpc_ns: persisted.into(),
            }))
        }
        _ => Err(invalid(
            "coordinator quota settlement clock does not match its schema",
        )),
    }
}

fn verify_settlement(
    reserve: &Reserved,
    settled: &Settled,
    previous: &LedgerWrite,
    previous_qpc: Option<u64>,
    operation: &str,
    limit: u64,
) -> io::Result<CoordinatorCharge> {
    if settled.schema != reserve.schema
        || settled.generation != reserve.generation
        || settled.desktop_sha256 != reserve.desktop_sha256
        || settled.route != reserve.route
        || settled.operation != operation
        || settled.reserved != limit
        || settled.write.pid != reserve.write.pid
        || settled.write.day < previous.day
        || settled.write.durable_elapsed_ns < previous.durable_elapsed_ns
        || (!settled.receiver_attempted && (settled.rx != 0 || settled.tx != 0))
    {
        return Err(invalid(
            "coordinator settlement differs from the source generation, reservation or order",
        ));
    }
    let timing = verify_timing(reserve, settled, previous_qpc)?;
    let observed = raw_book(settled.write.before.as_deref())?;
    let mut expected = raw_book(Some(&previous.after))?;
    if expected.roll(observed.day).is_err()
        || reserve
            .requests
            .iter()
            .any(|(key, _)| expected.operations.get(key) != observed.operations.get(key))
    {
        return Err(invalid(
            "coordinator ledger lost or changed a scoped reservation or settlement",
        ));
    }
    let charged = settled
        .rx
        .checked_add(settled.tx)
        .ok_or_else(|| invalid("coordinator wire total overflows"))?;
    replay_write(&settled.write, |ledger| {
        if !ledger
            .operations
            .get(operation)
            .is_some_and(|hold| hold.reserved == limit && hold.settled.is_none())
        {
            return Err(invalid(
                "coordinator settlement does not start with the open reservation",
            ));
        }
        ledger.finish(operation, Some(charged))
    })?;
    Ok(CoordinatorCharge {
        local_day: settled.write.day,
        reserved_bytes: limit,
        charged_bytes: charged,
        returned_bytes: limit - charged,
        receiver_tls_rx: settled.rx,
        receiver_tls_tx: settled.tx,
        timing,
    })
}

pub(crate) fn verify(
    directory: &Directory,
    pins: &Pins,
    anchors: &Anchors,
    transcripts: &BTreeMap<Role, Transcript>,
) -> io::Result<BTreeMap<Role, CoordinatorCharge>> {
    let route = anchors
        .traffic_probe
        .as_ref()
        .ok_or_else(|| invalid("quota needs the verified short traffic scope"))?;
    let isolation = anchors
        .isolation_probe
        .as_ref()
        .ok_or_else(|| invalid("quota needs the independently pinned receiver grants"))?;
    if !pins.settlement_sha256.keys().copied().eq(PEERS)
        || !transcripts.keys().copied().eq(PEERS)
        || !isolation.receivers.keys().copied().eq(PEERS)
    {
        return Err(invalid(
            "coordinator quota requires all three receiver records",
        ));
    }
    let reserve: Reserved = pinned(directory, "quota-reserved.json", &pins.reservation_sha256)?;
    if reserve.generation != route.generation
        || reserve.route != route.route
        || reserve.desktop_sha256 != anchors.scope.desktop
    {
        return Err(invalid(
            "coordinator quota belongs to a different build or route",
        ));
    }
    let requests = PEERS
        .iter()
        .map(|role| {
            let grant = &isolation.receivers[role].grant;
            let operations = u32::try_from(grant.reads().len() + 1).map_err(io::Error::other)?;
            Ok((
                format!("short/{}/{}", route.generation, role.name()),
                planned_wire_window(operations)?,
            ))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mut previous_qpc = verify_reserve(&reserve, &requests)?;
    let mut previous = None;
    PEERS
        .into_iter()
        .zip(requests)
        .map(|(role, (operation, limit))| {
            let settled: Settled = pinned(
                directory,
                &format!("quota-settled-{}.json", role.name()),
                &pins.settlement_sha256[&role],
            )?;
            let observed = transcripts[&role].direction();
            if settled.role != role
                || settled.run != isolation.receivers[&role].grant.run()
                || !settled.receiver_attempted
                || settled.rx != observed.tls_rx
                || settled.tx != observed.tls_tx
            {
                return Err(invalid(
                    "coordinator quota and signed G/X refer to different receiver activity",
                ));
            }
            let charge = verify_settlement(
                &reserve,
                &settled,
                previous.as_ref().unwrap_or(&reserve.write),
                previous_qpc,
                &operation,
                limit,
            )?;
            previous_qpc = charge
                .timing
                .as_ref()
                .map(|timing| qpc(&timing.settled_observed_qpc_ns))
                .transpose()?;
            previous = Some(settled.write);
            Ok((role, charge))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinator_replays_one_batch_reservation_and_releases_proven_zero_wire() -> io::Result<()> {
        let expect = PEERS.map(|role| (format!("short/8/{}", role.name()), 100));
        let opening = r#"{"day":7,"operations":{"short/8/mac":{"reserved":100,"settled":null},"short/8/rog":{"reserved":100,"settled":null},"short/8/s21":{"reserved":100,"settled":null}}}"#;
        let mut reserve = Reserved {
            schema: 1,
            role: Role::Msi,
            generation: "8".into(),
            desktop_sha256: "a".repeat(64),
            route: "b".repeat(64),
            available: 300,
            requests: expect.to_vec(),
            reserved_observed_qpc_ns: None,
            write: LedgerWrite {
                day: 7,
                pid: 16,
                durable_elapsed_ns: 8,
                before: None,
                after: opening.into(),
            },
        };
        verify_reserve(&reserve, &expect)?;
        assert!(verify_reserve(&reserve, &expect[..2]).is_err());
        let mut settle = Settled {
            schema:1, role:Role::Rog, generation:reserve.generation.clone(), desktop_sha256:reserve.desktop_sha256.clone(),
            route:reserve.route.clone(),run:"3".repeat(16),operation:expect[0].0.clone(),reserved:100,
            receiver_attempted:false,rx:0,tx:0,
            receiver_drained_observed_qpc_ns:None,settled_observed_qpc_ns:None,
            write:LedgerWrite {day:8,pid:16,durable_elapsed_ns:12,before:Some(opening.into()),
                after:r#"{"day":8,"operations":{"short/8/mac":{"reserved":100,"settled":null},"short/8/rog":{"reserved":100,"settled":0},"short/8/s21":{"reserved":100,"settled":null}}}"#.into() },
        };
        let check = |settle: &Settled| {
            verify_settlement(&reserve, settle, &reserve.write, None, &expect[0].0, 100)
        };
        assert_eq!(check(&settle)?.returned_bytes, 100);
        settle.tx = 1;
        assert!(check(&settle).is_err());
        settle.tx = 0;
        settle.write.pid = 17;
        assert!(check(&settle).is_err());
        settle.write.pid = 16;
        settle.write.before = Some(settle.write.after.clone());
        assert!(check(&settle).is_err());

        reserve.schema = 2;
        reserve.reserved_observed_qpc_ns = Some("100".into());
        assert_eq!(verify_reserve(&reserve, &expect)?, Some(100));
        settle.schema = 2;
        settle.write.before = Some(opening.into());
        settle.receiver_attempted = true;
        settle.receiver_drained_observed_qpc_ns = Some("120".into());
        settle.settled_observed_qpc_ns = Some("150".into());
        let timed = |settle: &Settled, previous| {
            verify_settlement(
                &reserve,
                settle,
                &reserve.write,
                previous,
                &expect[0].0,
                100,
            )
        };
        let charge = timed(&settle, Some(110))?;
        assert_eq!(charge.timing.unwrap().settled_observed_qpc_ns, "150");
        assert!(timed(&settle, Some(121)).is_err());
        settle.receiver_drained_observed_qpc_ns = Some("151".into());
        assert!(timed(&settle, Some(110)).is_err());
        settle.receiver_drained_observed_qpc_ns = None;
        assert!(timed(&settle, Some(110)).is_err());
        settle.receiver_attempted = false;
        assert!(timed(&settle, Some(110)).is_ok());
        Ok(())
    }

    #[test]
    fn coordinator_rejects_lost_scoped_charges_without_blocking_rollover() -> io::Result<()> {
        let requests = PEERS.map(|role| (format!("short/8/{}", role.name()), 100));
        let mut opened = raw_book(None)?;
        opened.roll(7)?;
        let charges: Vec<_> = requests
            .iter()
            .map(|(name, amount)| (name.as_str(), *amount))
            .collect();
        opened.reserve_exact(300, &charges)?;
        let reserve = Reserved {
            schema: 1,
            role: Role::Msi,
            generation: "8".into(),
            route: "b".repeat(64),
            desktop_sha256: "a".repeat(64),
            available: 300,
            requests: requests.to_vec(),
            reserved_observed_qpc_ns: None,
            write: LedgerWrite {
                day: 7,
                pid: 16,
                durable_elapsed_ns: 8,
                before: None,
                after: serde_json::to_string(&opened)?,
            },
        };
        verify_reserve(&reserve, &requests)?;
        let settle =
            |(role, index): (Role, usize), before: &str, day, elapsed, rx| -> io::Result<Settled> {
                let operation = requests[index].0.clone();
                let mut after = raw_book(Some(before))?;
                after.roll(day)?;
                after.finish(&operation, Some(rx))?;
                Ok(Settled {
                    schema: 1,
                    role,
                    generation: reserve.generation.clone(),
                    desktop_sha256: reserve.desktop_sha256.clone(),
                    route: reserve.route.clone(),
                    run: "3".repeat(16),
                    operation,
                    reserved: 100,
                    receiver_attempted: true,
                    receiver_drained_observed_qpc_ns: None,
                    settled_observed_qpc_ns: None,
                    rx,
                    tx: 0,
                    write: LedgerWrite {
                        day,
                        pid: 16,
                        durable_elapsed_ns: elapsed,
                        before: Some(before.into()),
                        after: serde_json::to_string(&after)?,
                    },
                })
            };
        let rog = settle((Role::Rog, 0), &reserve.write.after, 7, 10, 7)?;
        assert_eq!(
            verify_settlement(&reserve, &rog, &reserve.write, None, &requests[0].0, 100)?
                .charged_bytes,
            7
        );
        let check_mac = |settled: &Settled| {
            verify_settlement(&reserve, settled, &rog.write, None, &requests[1].0, 100)
        };
        let reopened = settle((Role::Mac, 1), &reserve.write.after, 7, 12, 11)?;
        assert!(check_mac(&reopened).is_err());

        let mut current = raw_book(Some(&rog.write.after))?;
        current.hold("unrelated/worker", 1);
        let other_work = settle((Role::Mac, 1), &serde_json::to_string(&current)?, 7, 12, 11)?;
        assert_eq!(check_mac(&other_work)?.charged_bytes, 11);
        current.roll(8)?;
        let rolled = settle((Role::Mac, 1), &serde_json::to_string(&current)?, 8, 12, 11)?;
        assert_eq!(check_mac(&rolled)?.local_day, 8);
        current.hold(&requests[0].0, 100);
        let resurrected = settle((Role::Mac, 1), &serde_json::to_string(&current)?, 8, 12, 11)?;
        assert!(check_mac(&resurrected).is_err());
        Ok(())
    }
}
