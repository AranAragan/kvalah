use crate::{Result, err, sql_error};
use kvalah_core::{ErrorCode, Sha256Digest, Timestamp};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct TrafficCharge {
    pub day: String,
    pub consumed: u64,
    pub duplicate: bool,
}

/// UTC, like the Storage Peer oracle. Keep the last day on clock rollback and
/// bind each request identity to the original charge for the lifetime of its day.
pub fn account_traffic(
    tx: &Transaction<'_>,
    key: Sha256Digest,
    bytes: u64,
    at: Timestamp,
    limit: u64,
) -> Result<TrafficCharge> {
    tx.execute_batch("CREATE TABLE IF NOT EXISTS kvalah_traffic_charges_v1 (id TEXT PRIMARY KEY,day TEXT NOT NULL,bytes INTEGER NOT NULL)")
        .map_err(sql_error)?;
    let key = key.to_string();
    let day: String = tx
        .query_row(
            "SELECT strftime('%Y-%m-%d',?/1000,'unixepoch')",
            [at.get()],
            |r| r.get(0),
        )
        .map_err(sql_error)?;
    let prior = tx
        .query_row("SELECT day,bytes FROM traffic WHERE id=1", [], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?))
        })
        .optional()
        .map_err(sql_error)?;
    let before = prior.clone().unwrap_or_default();
    let known = tx
        .query_row(
            "SELECT day,bytes FROM kvalah_traffic_charges_v1 WHERE id=?",
            [&key],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?)),
        )
        .optional()
        .map_err(sql_error)?;
    if let Some((_, prev)) = known {
        if prev != bytes {
            return Err(err(ErrorCode::DuplicateDifferent, "request charge differs"));
        }
        return Ok(TrafficCharge {
            day: before.0,
            consumed: before.1,
            duplicate: true,
        });
    }
    if before.0 > day {
        return Err(err(ErrorCode::ClockSkew, "traffic day moved backwards"));
    }
    if day > before.0 {
        tx.execute(
            "DELETE FROM kvalah_traffic_charges_v1 WHERE day < date(?,'-1 day')",
            [&day],
        )
        .map_err(sql_error)?;
    }
    let count: u64 = tx
        .query_row("SELECT count(*) FROM kvalah_traffic_charges_v1", [], |r| {
            r.get(0)
        })
        .map_err(sql_error)?;
    if count >= 262_144 {
        return Err(err(
            ErrorCode::TrafficCap,
            "storage traffic accounting capacity reached",
        ));
    }
    let used = if before.0 == day { before.1 } else { 0 };
    let consumed = used
        .checked_add(bytes)
        .filter(|n| *n <= limit && *n <= kvalah_core::MAX_SAFE_INTEGER)
        .ok_or_else(|| err(ErrorCode::TrafficCap, "daily traffic cap reached"))?;
    tx.execute("INSERT INTO traffic VALUES(1,?,?) ON CONFLICT(id) DO UPDATE SET day=excluded.day,bytes=excluded.bytes",params![day,consumed]).map_err(sql_error)?;
    tx.execute(
        "INSERT INTO kvalah_traffic_charges_v1 VALUES(?,?,?)",
        params![key, day, bytes],
    )
    .map_err(sql_error)?;
    Ok(TrafficCharge {
        day,
        consumed,
        duplicate: false,
    })
}

/// Undo this process's own reservation only while the request is known unsent.
/// The storage-peer accounting database is shared with other local request lanes.
pub fn refund_unsent_traffic(tx: &Transaction<'_>, key: Sha256Digest, bytes: u64) -> Result<u64> {
    let key = key.to_string();
    let charge = tx
        .query_row(
            "SELECT day FROM kvalah_traffic_charges_v1 WHERE id=? AND bytes=?",
            params![key, bytes],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql_error)?;
    if let Some(day) = charge {
        tx.execute(
            "UPDATE traffic SET bytes=bytes-? WHERE id=1 AND day=? AND bytes>=?",
            params![bytes, day, bytes],
        )
        .map_err(sql_error)?;
        tx.execute("DELETE FROM kvalah_traffic_charges_v1 WHERE id=?", [&key])
            .map_err(sql_error)?;
    }
    tx.query_row(
        "SELECT coalesce((SELECT bytes FROM traffic WHERE id=1),0)",
        [],
        |r| r.get(0),
    )
    .map_err(sql_error)
}

fn storage_get_table(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS kvalah_storage_get_reservations_v1 (
         id TEXT PRIMARY KEY, bytes INTEGER NOT NULL CHECK(bytes > 0))",
    )
    .map_err(sql_error)
}

/// Hold quota until the request owner records dispatch intent. No network call
/// can use a merely reserved entry.
pub fn reserve_storage_get(
    tx: &Transaction<'_>,
    key: Sha256Digest,
    bytes: u64,
    at: Timestamp,
    limit: u64,
) -> Result<()> {
    storage_get_table(tx)?;
    account_traffic(tx, key, bytes, at, limit)?;
    tx.execute(
        "INSERT INTO kvalah_storage_get_reservations_v1 VALUES (?,?)",
        params![key.to_string(), bytes],
    )
    .map_err(sql_error)?;
    Ok(())
}

/// The Worker must durably record intent before handing its request to HTTP.
/// Once intent exists, a reboot must conservatively keep the charge.
pub fn begin_storage_get(tx: &Transaction<'_>, key: Sha256Digest, bytes: u64) -> Result<u64> {
    if tx
        .execute(
            "DELETE FROM kvalah_storage_get_reservations_v1 WHERE id=? AND bytes=?",
            params![key.to_string(), bytes],
        )
        .map_err(sql_error)?
        != 1
    {
        return Err(err(ErrorCode::Stale, "Storage GET reservation is absent"));
    }
    tx.query_row("SELECT bytes FROM traffic WHERE id=1", [], |row| row.get(0))
        .map_err(sql_error)
}

/// Only the request owner calls this when it can prove it never initiated HTTP.
pub fn refund_storage_get(tx: &Transaction<'_>, key: Sha256Digest, bytes: u64) -> Result<u64> {
    storage_get_table(tx)?;
    tx.execute(
        "DELETE FROM kvalah_storage_get_reservations_v1 WHERE id=? AND bytes=?",
        params![key.to_string(), bytes],
    )
    .map_err(sql_error)?;
    refund_unsent_traffic(tx, key, bytes)
}

/// Runs when the Worker opens its fenced writer, before any new work starts.
/// The surviving reservations have no durable dispatch intent.
pub fn recover_storage_gets(tx: &Transaction<'_>) -> Result<()> {
    storage_get_table(tx)?;
    let pending = {
        let mut rows = tx
            .prepare("SELECT id,bytes FROM kvalah_storage_get_reservations_v1")
            .map_err(sql_error)?;
        rows.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))
            .map_err(sql_error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(sql_error)?
    };
    for (key, bytes) in pending {
        refund_storage_get(tx, key.parse()?, bytes)?;
    }
    Ok(())
}
