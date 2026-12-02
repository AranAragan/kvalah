use crate::{Result, err, sql_error};
use kvalah_core::ErrorCode;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use serde::Serialize;
use std::path::Path;
use std::time::{Duration, Instant};

const WAL_RESET_FIXED: i32 = 3_051_003;

#[derive(Debug, Serialize)]
pub struct Diagnostics {
    pub sqlite_version: String,
    pub sqlite_source_id: String,
    pub version_number: i32,
    pub compile_options: Vec<String>,
    pub journal_mode: String,
    pub locking_mode: String,
    pub synchronous: i64,
    pub foreign_keys: bool,
    pub query_only: bool,
    pub busy_timeout_ms: i64,
    pub integrity_check: String,
    pub foreign_key_violations: usize,
}

pub fn diagnostics(conn: &Connection) -> Result<Diagnostics> {
    let query_string = |query| {
        conn.query_row(query, [], |r| r.get::<_, String>(0))
            .map_err(sql_error)
    };
    let query_int = |query| {
        conn.query_row(query, [], |r| r.get::<_, i64>(0))
            .map_err(sql_error)
    };
    let mut compiled = conn.prepare("PRAGMA compile_options").map_err(sql_error)?;
    let compile_options = compiled
        .query_map([], |r| r.get(0))
        .map_err(sql_error)?
        .collect::<std::result::Result<Vec<String>, _>>()
        .map_err(sql_error)?;
    let mut fk = conn
        .prepare("PRAGMA foreign_key_check")
        .map_err(sql_error)?;
    let mut violations = fk.query([]).map_err(sql_error)?;
    let mut count = 0;
    while violations.next().map_err(sql_error)?.is_some() {
        count += 1;
    }
    Ok(Diagnostics {
        sqlite_version: query_string("SELECT sqlite_version()")?,
        sqlite_source_id: query_string("SELECT sqlite_source_id()")?,
        version_number: rusqlite::version_number(),
        compile_options,
        journal_mode: query_string("PRAGMA journal_mode")?,
        locking_mode: query_string("PRAGMA locking_mode")?,
        synchronous: query_int("PRAGMA synchronous")?,
        foreign_keys: query_int("PRAGMA foreign_keys")? == 1,
        query_only: query_int("PRAGMA query_only")? == 1,
        busy_timeout_ms: query_int("PRAGMA busy_timeout")?,
        integrity_check: query_string("PRAGMA integrity_check")?,
        foreign_key_violations: count,
    })
}

pub(crate) fn require_integrity(conn: &Connection) -> Result<()> {
    let info = diagnostics(conn)?;
    if info.integrity_check != "ok" || info.foreign_key_violations != 0 {
        return Err(err(
            ErrorCode::HashMismatch,
            "SQLite integrity or foreign key check failed",
        ));
    }
    Ok(())
}

pub struct ReadOnly(Connection);

impl ReadOnly {
    pub fn open(file: &Path) -> Result<Self> {
        let conn = connect(
            file,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.execute_batch(
            "PRAGMA query_only=ON; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;",
        )
        .map_err(sql_error)?;
        Ok(Self(conn))
    }

    pub fn connection(&self) -> &Connection {
        &self.0
    }

    pub(crate) fn connection_mut(&mut self) -> &mut Connection {
        &mut self.0
    }
}

pub(crate) fn connect(file: &Path, flags: OpenFlags) -> Result<Connection> {
    if rusqlite::version_number() < WAL_RESET_FIXED {
        return Err(err(
            ErrorCode::Unavailable,
            "linked SQLite has no verified WAL-reset fix",
        ));
    }
    #[cfg(target_os = "macos")]
    let resolved = darwin_database_path(file);
    #[cfg(target_os = "macos")]
    let file = resolved.as_ref();
    Connection::open_with_flags(file, flags).map_err(sql_error)
}

#[cfg(target_os = "macos")]
fn darwin_database_path(path: &Path) -> std::borrow::Cow<'_, Path> {
    // Darwin exposes its temporary roots through system links. The SQLite
    // Unix VFS rejects links in any component under SQLITE_OPEN_NOFOLLOW.
    // Resolve only these system aliases; SQLite still checks the full suffix.
    for (alias, physical) in [("/var", "private/var"), ("/tmp", "private/tmp")] {
        if let Ok(suffix) = path.strip_prefix(alias)
            && let Ok(target) = std::fs::read_link(alias)
            && (target == Path::new(physical) || target == Path::new("/").join(physical))
        {
            return std::borrow::Cow::Owned(Path::new("/").join(physical).join(suffix));
        }
    }
    std::borrow::Cow::Borrowed(path)
}

pub(crate) fn connect_writer(file: &Path, wal: bool, timeout: Duration) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let conn = connect(file, flags)?;
    conn.busy_timeout(timeout).map_err(sql_error)?;
    conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL; PRAGMA trusted_schema=OFF; PRAGMA locking_mode=EXCLUSIVE;")
        .map_err(sql_error)?;
    let journal = if wal { "WAL" } else { "DELETE" };
    let active: String = conn
        .query_row(&format!("PRAGMA journal_mode={journal}"), [], |r| r.get(0))
        .map_err(sql_error)?;
    if !active.eq_ignore_ascii_case(journal) {
        return Err(err(
            ErrorCode::Unavailable,
            "SQLite could not establish the journal contract",
        ));
    }
    // Upgrade to an actual exclusive lock, even if the first caller will only
    // inspect the store. A legacy unfenced writer must fail before handoff.
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(sql_error)?;
    conn.execute_batch(&format!(
        "BEGIN EXCLUSIVE; PRAGMA user_version={version}; COMMIT;"
    ))
    .map_err(sql_error)?;
    Ok(conn)
}

/// Retry only entry to the write transaction. The closure runs once, so a
/// failed commit or observer cannot repeat an external effect.
pub fn write_transaction<T>(
    conn: &mut Connection,
    budget: Duration,
    operation: impl FnOnce(&mut Transaction<'_>) -> Result<T>,
) -> Result<T> {
    let start = Instant::now();
    loop {
        match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
            Ok(mut transaction) => {
                let result = operation(&mut transaction)?;
                transaction.commit().map_err(sql_error)?;
                return Ok(result);
            }
            Err(e)
                if matches!(
                    e.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                ) && start.elapsed() < budget =>
            {
                std::thread::sleep(
                    Duration::from_millis(10).min(budget.saturating_sub(start.elapsed())),
                );
            }
            Err(e) => return Err(sql_error(e)),
        }
    }
}
