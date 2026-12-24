//! Replay MSI's one aggregate reservation and each provider-facing settlement.
use super::{Directory, LedgerWrite, RECORD_LIMIT, Role, invalid, member, replay_write, sha256};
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

pub(super) fn collect_pins(directory: &Directory) -> io::Result<Pins> {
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
}

#[derive(Serialize)]
pub(crate) struct CoordinatorCharge {
    local_day: u32,
    reserved_bytes: u64,
    charged_bytes: u64,
    returned_bytes: u64,
    receiver_tls_rx: u64,
    receiver_tls_tx: u64,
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

fn verify_reserve(reserve: &Reserved, requests: &[(String, u64)]) -> io::Result<()> {
    if reserve.schema != 1
        || reserve.role != Role::Msi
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
    })
}

fn verify_settlement(
    reserve: &Reserved,
    settled: &Settled,
    previous: (u32, u64),
    operation: &str,
    limit: u64,
) -> io::Result<CoordinatorCharge> {
    if settled.schema != 1
        || settled.generation != reserve.generation
        || settled.desktop_sha256 != reserve.desktop_sha256
        || settled.route != reserve.route
        || settled.operation != operation
        || settled.reserved != limit
        || settled.write.pid != reserve.write.pid
        || settled.write.day < previous.0
        || settled.write.durable_elapsed_ns < previous.1
        || (!settled.receiver_attempted && (settled.rx != 0 || settled.tx != 0))
    {
        return Err(invalid(
            "coordinator settlement differs from the source generation, reservation or order",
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
    verify_reserve(&reserve, &requests)?;
    let mut previous = (reserve.write.day, reserve.write.durable_elapsed_ns);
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
            let charge = verify_settlement(&reserve, &settled, previous, &operation, limit)?;
            previous = (settled.write.day, settled.write.durable_elapsed_ns);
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
        let reserve = Reserved {
            schema: 1,
            role: Role::Msi,
            generation: "8".into(),
            desktop_sha256: "a".repeat(64),
            route: "b".repeat(64),
            available: 300,
            requests: expect.to_vec(),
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
            write:LedgerWrite {day:8,pid:16,durable_elapsed_ns:12,before:Some(opening.into()),
                after:r#"{"day":8,"operations":{"short/8/mac":{"reserved":100,"settled":null},"short/8/rog":{"reserved":100,"settled":0},"short/8/s21":{"reserved":100,"settled":null}}}"#.into() },
        };
        let check =
            |settle: &Settled| verify_settlement(&reserve, settle, (7, 8), &expect[0].0, 100);
        assert_eq!(check(&settle)?.returned_bytes, 100);
        settle.tx = 1;
        assert!(check(&settle).is_err());
        settle.tx = 0;
        settle.write.pid = 17;
        assert!(check(&settle).is_err());
        settle.write.pid = 16;
        settle.write.before = Some(settle.write.after.clone());
        assert!(check(&settle).is_err());
        Ok(())
    }
}
