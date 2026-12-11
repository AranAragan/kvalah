use crate::{Observer, Phase, Result, err, sql_error, sqlite::write_transaction};
use kvalah_core::{ErrorCode, Sha256Digest};
use kvalah_protocol::hash::sha256;
use rusqlite::{Connection, OptionalExtension, types::ValueRef};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};

const COORDINATOR: [&str; 3] = [
    include_str!("../schema/coordinator-1.sql"),
    include_str!("../schema/coordinator-2.sql"),
    include_str!("../schema/coordinator-3.sql"),
];
const FUSION_REGISTRY: &str = include_str!("../schema/fusion-registry.sql");
const FUSION_QUEUE: &str = include_str!("../schema/fusion-queue.sql");
const FUSION_QUEUE_INDEXES: &str = include_str!("../schema/fusion-queue-indexes.sql");
const FUSION_EVIDENCE: &str = include_str!("../schema/fusion-evidence.sql");
const FUSION_CONTROLS: &str = include_str!("../schema/fusion-controls.sql");
const ADD_ROUND: &str = "ALTER TABLE leases ADD COLUMN round INTEGER NOT NULL DEFAULT 1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Store {
    Coordinator,
    Fusion,
    StepOutbox,
    StoragePeer,
}

impl Store {
    pub const ALL: [Self; 4] = [
        Self::Coordinator,
        Self::Fusion,
        Self::StepOutbox,
        Self::StoragePeer,
    ];
    pub const fn relative_path(self) -> &'static str {
        match self {
            Self::Coordinator => "coordinator/db/coordinator.sqlite",
            Self::Fusion => "fusion/fusion.sqlite",
            Self::StepOutbox => "worker/fusion-step-outbox.sqlite",
            Self::StoragePeer => "storage-peer/storage-traffic.sqlite",
        }
    }
    pub(crate) const fn wal(self) -> bool {
        !matches!(self, Self::StepOutbox)
    }
    pub(crate) const fn timeout(self) -> Duration {
        Duration::from_millis(if matches!(self, Self::StoragePeer) {
            2_000
        } else {
            5_000
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub enum FusionFeature {
    Training,
    Evaluation,
    Composition,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Migration {
    pub id: String,
    pub build_id: String,
    pub source: String,
    pub target: String,
    pub ddl_sha256: Sha256Digest,
    pub outcome: String,
    pub before: LogicalDigest,
    pub after: LogicalDigest,
    pub backup: Option<String>,
    pub watermark: Sha256Digest,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogicalDigest {
    pub sha256: Sha256Digest,
    pub rows: std::collections::BTreeMap<String, u64>,
}

fn exists(conn: &Connection, table: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?)",
        [table],
        |r| r.get(0),
    )
    .map_err(sql_error)
}

pub(crate) fn migrate(
    store: Store,
    conn: &mut Connection,
    scratch: &Path,
    build_id: &str,
    observe: &Observer,
) -> Result<()> {
    match store {
        Store::Coordinator => coordinator(conn, scratch, build_id, observe),
        Store::Fusion => {
            let upgrading =
                exists(conn, "experts")? && !exists(conn, "fusion_expert_test_measurements_v1")?;
            let training = exists(conn, "runs")?;
            if upgrading {
                let mut sql = FUSION_REGISTRY.to_owned();
                if training {
                    sql.push_str(&queue_sql(conn)?);
                }
                if exists(conn, "fusion_evaluation_runs_v1")? {
                    sql.push_str(FUSION_CONTROLS);
                    sql.push_str(include_str!("../schema/fusion-evaluation.sql"));
                }
                return apply(
                    conn,
                    scratch,
                    build_id,
                    observe,
                    None,
                    ("fusion-dev7-dev8", "fusion-dev7", "fusion-dev8", &sql),
                    true,
                );
            }
            write_transaction(conn, store.timeout(), |tx| {
                tx.execute_batch(FUSION_REGISTRY).map_err(sql_error)
            })
        }
        Store::StepOutbox | Store::StoragePeer => {
            let ddl = if store == Store::StepOutbox {
                include_str!("../schema/outbox.sql")
            } else {
                include_str!("../schema/traffic.sql")
            };
            write_transaction(conn, store.timeout(), |tx| {
                tx.execute_batch(ddl).map_err(sql_error)
            })
        }
    }
}

fn coordinator(
    conn: &mut Connection,
    scratch: &Path,
    build: &str,
    observe: &Observer,
) -> Result<()> {
    let mut from = if exists(conn, "meta")? {
        let value: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_error)?;
        match value.as_deref() {
            None => 0,
            Some("1") => 1,
            Some("2") => 2,
            Some("3") => 3,
            _ => {
                return Err(err(
                    ErrorCode::UnsupportedProtocol,
                    "unknown Coordinator schema version",
                ));
            }
        }
    } else {
        0
    };
    while from < COORDINATOR.len() {
        let target = from + 1;
        let id = format!("coordinator-v{from}-v{target}");
        let mut sql = COORDINATOR[from].to_string();
        if from == 0 && exists(conn, "meta")? {
            sql = sql
                .split_once(';')
                .expect("first DDL creates meta")
                .1
                .into();
        }
        apply(
            conn,
            scratch,
            build,
            observe,
            Some(target),
            (&id, &from.to_string(), &target.to_string(), &sql),
            from != 0,
        )?;
        from = target;
    }
    Ok(())
}

fn queue_sql(conn: &Connection) -> Result<String> {
    let old_leases = exists(conn, "leases")?
        && !conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('leases') WHERE name='round')",
                [],
                |r| r.get::<_, bool>(0),
            )
            .map_err(sql_error)?;
    let mut sql = format!("{FUSION_QUEUE}\n{FUSION_CONTROLS}\n{FUSION_EVIDENCE}\n");
    if old_leases {
        sql.push_str(ADD_ROUND);
        sql.push(';');
    }
    sql.push_str(FUSION_QUEUE_INDEXES);
    Ok(sql)
}

pub(crate) fn activate(
    conn: &mut Connection,
    feature: FusionFeature,
    scratch: &Path,
    build: &str,
    observe: &Observer,
) -> Result<()> {
    let (id, ddl, preimage) = match feature {
        FusionFeature::Training => ("fusion-training", queue_sql(conn)?,
            exists(conn,"runs")? && (!exists(conn,"fusion_decisions")?
                || !conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('leases') WHERE name='round')", [], |r| r.get::<_, bool>(0)).map_err(sql_error)?)),
        FusionFeature::Evaluation => ("fusion-evaluation", format!("{FUSION_CONTROLS}\n{}", include_str!("../schema/fusion-evaluation.sql")), false),
        FusionFeature::Composition => ("fusion-composition", include_str!("../schema/fusion-composition.sql").into(), false),
    };
    let key = format!("kvalah.rust.migration.{id}");
    if conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM settings WHERE key=?)",
            [&key],
            |r| r.get::<_, bool>(0),
        )
        .map_err(sql_error)?
    {
        return Ok(());
    }
    apply(
        conn,
        scratch,
        build,
        observe,
        None,
        (id, "fusion", id, &ddl),
        preimage,
    )
}

fn apply(
    conn: &mut Connection,
    scratch: &Path,
    build: &str,
    observe: &Observer,
    version: Option<usize>,
    (id, source, target, ddl): (&str, &str, &str, &str),
    save_preimage: bool,
) -> Result<()> {
    let before = logical_digest(conn)?;
    let backup = if save_preimage {
        let name = format!("{id}-{}.sqlite", crate::files::random_name("preimage")?);
        crate::backup::copy_database(conn, &scratch.join(&name))?;
        Some(format!("migrations/{name}"))
    } else {
        None
    };
    write_transaction(conn, Duration::from_secs(5), |tx| {
        tx.execute_batch(ddl).map_err(sql_error)?;
        observe(Phase::DuringMigration)?;
        if let Some(v) = version {
            tx.execute(
                "INSERT OR REPLACE INTO meta(key,value) VALUES('schema_version',?)",
                [v.to_string()],
            )
            .map_err(sql_error)?;
        }
        crate::sqlite::require_integrity(tx)?;
        let after = logical_digest(tx)?;
        let entry = Migration {
            id: id.into(),
            build_id: build.into(),
            source: source.into(),
            target: target.into(),
            ddl_sha256: sha256(ddl.as_bytes()),
            outcome: "committed".into(),
            watermark: after.sha256,
            backup,
            before,
            after,
        };
        let table = if version.is_some() {
            "meta"
        } else {
            "settings"
        };
        tx.execute(
            &format!("INSERT INTO {table}(key,value) VALUES(?,?)"),
            [
                format!("kvalah.rust.migration.{id}"),
                serde_json::to_string(&entry)
                    .map_err(|_| err(ErrorCode::Internal, "could not encode migration record"))?,
            ],
        )
        .map_err(sql_error)?;
        Ok(())
    })
}

pub fn catalog(conn: &Connection) -> Result<serde_json::Value> {
    use serde_json::json;
    let mut query = conn.prepare("SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY type,name").map_err(sql_error)?;
    let mut rows = query.query([]).map_err(sql_error)?;
    let mut objects = Vec::new();
    while let Some(row) = rows.next().map_err(sql_error)? {
        let kind: String = row.get(0).map_err(sql_error)?;
        let name: String = row.get(1).map_err(sql_error)?;
        let table: String = row.get(2).map_err(sql_error)?;
        let ddl: String = row.get(3).map_err(sql_error)?;
        let mut object = json!({"type":kind,"name":name,"table":table,"ddl":ddl});
        if kind == "table" {
            object["columns"] = pragma(conn, "table_xinfo", &name)?;
            object["foreign_keys"] = pragma(conn, "foreign_key_list", &name)?;
            let indexes = pragma(conn, "index_list", &name)?;
            let mut ordered = indexes.as_array().expect("array").clone();
            ordered.sort_by_key(|i| i[1].as_str().unwrap_or_default().to_owned());
            for index in &mut ordered {
                let values = index.as_array_mut().expect("array");
                values[0] = json!(0);
                let columns = pragma(conn, "index_xinfo", values[1].as_str().expect("index name"))?;
                values.push(columns);
            }
            object["indexes"] = json!(ordered);
        }
        objects.push(object);
    }
    Ok(json!(objects))
}

fn pragma(conn: &Connection, operation: &'static str, name: &str) -> Result<serde_json::Value> {
    let mut statement = conn
        .prepare(&format!("SELECT * FROM pragma_{operation}(?)"))
        .map_err(sql_error)?;
    let n = statement.column_count();
    let rows = statement
        .query_map([name], |r| {
            (0..n)
                .map(|i| r.get_ref(i).map(json_value))
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(sql_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql_error)?;
    Ok(serde_json::json!(rows))
}

fn json_value(value: ValueRef<'_>) -> serde_json::Value {
    use serde_json::json;
    match value {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(n) => json!(n),
        ValueRef::Real(n) => json!(n),
        ValueRef::Text(s) => json!(String::from_utf8_lossy(s)),
        ValueRef::Blob(b) => json!({"sha256":sha256(b),"bytes":b.len()}),
    }
}

/// Stable logical state. Raw text and BLOB are hashed as bytes, SQLite types
/// remain distinct, and administrative migration entries cannot hash themselves.
pub fn logical_digest(conn: &Connection) -> Result<LogicalDigest> {
    let mut tables = conn.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name").map_err(sql_error)?;
    let tables = tables
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(sql_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql_error)?;
    let mut counts = std::collections::BTreeMap::new();
    let mut hash = Sha256::new();
    for table in tables {
        let quoted = format!("\"{}\"", table.replace('"', "\"\""));
        let skip = match table.as_str() {
            "meta" | "settings" => "WHERE key NOT LIKE 'kvalah.rust.migration.%'",
            _ => "",
        };
        let mut query = conn
            .prepare(&format!("SELECT * FROM {quoted} {skip}"))
            .map_err(sql_error)?;
        let n = query.column_count();
        let order = (1..=n)
            .map(|i| format!("{i} COLLATE BINARY"))
            .collect::<Vec<_>>()
            .join(",");
        query = conn
            .prepare(&format!("SELECT * FROM {quoted} {skip} ORDER BY {order}"))
            .map_err(sql_error)?;
        let mut rows = query.query([]).map_err(sql_error)?;
        hash.update((table.len() as u64).to_le_bytes());
        hash.update(table.as_bytes());
        let mut count = 0;
        while let Some(row) = rows.next().map_err(sql_error)? {
            count += 1;
            hash.update([0xff]);
            for i in 0..n {
                match row.get_ref(i).map_err(sql_error)? {
                    ValueRef::Null => hash.update([0]),
                    ValueRef::Integer(x) => {
                        hash.update([1]);
                        hash.update(x.to_le_bytes());
                    }
                    ValueRef::Real(x) => {
                        hash.update([2]);
                        hash.update(x.to_bits().to_le_bytes());
                    }
                    ValueRef::Text(bytes) => {
                        hash.update([3]);
                        hash.update((bytes.len() as u64).to_le_bytes());
                        hash.update(bytes);
                    }
                    ValueRef::Blob(bytes) => {
                        hash.update([4]);
                        hash.update((bytes.len() as u64).to_le_bytes());
                        hash.update(bytes);
                    }
                }
            }
        }
        counts.insert(table, count);
    }
    Ok(LogicalDigest {
        sha256: Sha256Digest::from_bytes(hash.finalize().into()),
        rows: counts,
    })
}
