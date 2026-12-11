use crate::{
    Artifact, Backend, Observer, Phase, Profile, ReadOnly, Result, Store, err, files, io_error,
    logical_digest, sql_error,
};
use cap_std::fs::Dir;
use kvalah_core::{ErrorCode, Sha256Digest};
use kvalah_protocol::hash::sha256;
use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
    time::{Duration, Instant},
};

const MANIFEST: &str = "snapshot.json";
const COMPLETE: &str = "COMPLETE";
const LIMIT: u64 = 32 * 1024 * 1024 * 1024;
const FILE_LIMIT: usize = 65_536;
const ROOTS: &[&str] = &[
    "coordinator/cas",
    "fusion/artifacts",
    "fusion/weights",
    "worker/outbox",
    "manifests",
];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SnapshotMember {
    pub path: String,
    pub artifact: Artifact,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotManifest {
    pub format: String,
    pub generation: u64,
    pub watermark: Sha256Digest,
    pub logical: BTreeMap<Store, crate::schema::LogicalDigest>,
    pub files: Vec<SnapshotMember>,
}

pub(crate) fn copy_database(source: &Connection, destination: &Path) -> Result<()> {
    let parent = files::root(destination.parent().expect("database has a parent"))?;
    let leaf = destination
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| err(ErrorCode::InvalidSchema, "backup name"))?;
    files::create_file(&parent, leaf)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let mut dest = crate::sqlite::connect(destination, flags)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    {
        let backup = Backup::new(source, &mut dest).map_err(sql_error)?;
        loop {
            match backup.step(128).map_err(sql_error)? {
                StepResult::Done => break,
                StepResult::More if Instant::now() < deadline => (),
                StepResult::Busy | StepResult::Locked if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                _ => {
                    return Err(err(
                        ErrorCode::Unavailable,
                        "SQLite backup deadline reached",
                    ));
                }
            }
        }
    }
    dest.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;")
        .map_err(sql_error)?;
    crate::sqlite::require_integrity(&dest)?;
    dest.close().map_err(|(_, e)| sql_error(e))?;
    // Windows FlushFileBuffers requires a write-capable handle.
    fs::OpenOptions::new()
        .write(true)
        .open(destination)
        .map_err(io_error)?
        .sync_all()
        .map_err(io_error)?;
    files::sync_directory(&parent)
}

fn validate_segment(segment: &str) -> Result<()> {
    let base = segment
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let reserved = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if segment.len() > 240
        || segment.is_empty()
        || segment.starts_with('.')
        || segment.ends_with([' ', '.'])
        || segment
            .chars()
            .any(|c| c.is_control() || r#"\:<>"|?*"#.contains(c))
        || reserved.contains(&base.as_str())
    {
        return Err(err(
            ErrorCode::InvalidSchema,
            "invalid portable snapshot component",
        ));
    }
    Ok(())
}

fn split(path: &str) -> Result<(Vec<&str>, &str)> {
    let mut parts = path.split('/').collect::<Vec<_>>();
    if parts.len() > 12 {
        return Err(err(ErrorCode::TooLarge, "snapshot path nesting limit"));
    }
    for name in &parts {
        validate_segment(name)?;
    }
    let leaf = parts.pop().expect("split has a component");
    Ok((parts, leaf))
}

fn directory(base: &Dir, parts: &[&str], create: bool) -> Result<Dir> {
    let mut dir = base.try_clone().map_err(io_error)?;
    for name in parts {
        dir = if create {
            files::ensure_dir(&dir, name)?
        } else {
            files::subdir(&dir, Path::new(name))?
        };
    }
    Ok(dir)
}

fn member(root: &Dir, path: &str) -> Result<Artifact> {
    let (parts, leaf) = split(path)?;
    let mut file = files::regular(&directory(root, &parts, false)?, leaf)?;
    let (sha256, bytes) = files::stream(&mut file, &mut io::sink(), LIMIT)?;
    Ok(Artifact { sha256, bytes })
}

fn walk(
    dir: &Dir,
    prefix: &str,
    entries: &mut BTreeMap<String, Artifact>,
    depth: usize,
) -> Result<()> {
    if depth > 8 {
        return Err(err(ErrorCode::TooLarge, "snapshot subtree nesting limit"));
    }
    for item in dir.entries().map_err(io_error)? {
        let item = item.map_err(io_error)?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| err(ErrorCode::InvalidSchema, "non-UTF-8 snapshot entry"))?;
        if name == "tmp" && (prefix.ends_with("/cas") || prefix.ends_with("/artifacts")) {
            continue;
        }
        validate_segment(&name)?;
        let path = format!("{prefix}/{name}");
        let ty = item.file_type().map_err(io_error)?;
        if ty.is_dir() {
            walk(
                &files::subdir(dir, Path::new(&name))?,
                &path,
                entries,
                depth + 1,
            )?;
        } else {
            if entries.len() >= FILE_LIMIT {
                return Err(err(ErrorCode::TooLarge, "snapshot member limit"));
            }
            let mut f = files::regular(dir, &name)?;
            let (sha256, bytes) = files::stream(&mut f, &mut io::sink(), LIMIT)?;
            entries.insert(path, Artifact { sha256, bytes });
        }
    }
    Ok(())
}

fn side_files(root: &Dir) -> Result<BTreeMap<String, Artifact>> {
    let mut entries = BTreeMap::new();
    for prefix in ROOTS {
        let parts = prefix.split('/').collect::<Vec<_>>();
        match directory(root, &parts, false) {
            Ok(dir) => walk(&dir, prefix, &mut entries, 0)?,
            Err(e) if e.code == ErrorCode::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Ok(entries)
}

fn logical(
    connections: &BTreeMap<Store, Connection>,
) -> Result<BTreeMap<Store, crate::schema::LogicalDigest>> {
    connections
        .iter()
        .map(|(&store, conn)| Ok((store, logical_digest(conn)?)))
        .collect()
}

fn validate_refs(
    connections: &BTreeMap<Store, Connection>,
    side: &BTreeMap<String, Artifact>,
) -> Result<()> {
    let mut stmt = connections[&Store::Coordinator]
        .prepare("SELECT sha256,bytes FROM artifacts")
        .map_err(sql_error)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?)))
        .map_err(sql_error)?;
    for row in rows {
        let (hash, bytes) = row.map_err(sql_error)?;
        let sha256: Sha256Digest = hash.parse()?;
        if side.get(&format!("coordinator/cas/{}/{hash}", &hash[..2]))
            != Some(&Artifact { sha256, bytes })
        {
            return Err(err(
                ErrorCode::HashMismatch,
                "Coordinator CAS reference is missing or corrupt",
            ));
        }
    }
    let mut stmt = connections[&Store::Fusion]
        .prepare("SELECT hash,bytes FROM weight_files")
        .map_err(sql_error)?;
    for row in stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?)))
        .map_err(sql_error)?
    {
        let (hash, bytes) = row.map_err(sql_error)?;
        let sha256: Sha256Digest = hash.parse()?;
        if side.get(&format!("fusion/weights/{hash}")) != Some(&Artifact { sha256, bytes }) {
            return Err(err(
                ErrorCode::HashMismatch,
                "Fusion weight reference is missing or corrupt",
            ));
        }
    }
    Ok(())
}

fn hash_state(
    logical: &BTreeMap<Store, crate::schema::LogicalDigest>,
    side: &BTreeMap<String, Artifact>,
) -> Result<Sha256Digest> {
    let bytes = serde_json::to_vec(&(logical, side)).map_err(|_| {
        err(
            ErrorCode::Internal,
            "snapshot watermark could not be encoded",
        )
    })?;
    Ok(sha256(&bytes))
}

pub(crate) fn watermark(
    connections: &BTreeMap<Store, Connection>,
    root: &Dir,
) -> Result<Sha256Digest> {
    let side = side_files(root)?;
    validate_refs(connections, &side)?;
    hash_state(&logical(connections)?, &side)
}

pub(crate) fn snapshot(
    connections: &BTreeMap<Store, Connection>,
    source: &Dir,
    destination: &Path,
    generation: u64,
    observe: &Observer,
) -> Result<SnapshotManifest> {
    crate::fence::create_private_directory(destination)?;
    let target = files::root(destination)?;
    let logical = logical(connections)?;
    let side = side_files(source)?;
    validate_refs(connections, &side)?;
    let watermark = hash_state(&logical, &side)?;
    let mut members = Vec::new();
    for store in Store::ALL {
        let path = store.relative_path();
        let (parts, _) = split(path)?;
        directory(&target, &parts, true)?;
        copy_database(&connections[&store], &destination.join(path))?;
        members.push(SnapshotMember {
            path: path.into(),
            artifact: member(&target, path)?,
        });
        observe(Phase::DuringBackup)?;
    }
    for (path, artifact) in side {
        copy_member(source, &target, &path, artifact)?;
        members.push(SnapshotMember { path, artifact });
    }
    members.sort_by(|a, b| a.path.cmp(&b.path));
    let manifest = SnapshotManifest {
        format: "kvalah-storage-snapshot/1".into(),
        generation,
        watermark,
        logical,
        files: members,
    };
    let bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|_| err(ErrorCode::Internal, "snapshot manifest encoding failed"))?;
    files::replace(&target, MANIFEST, &bytes)?;
    verify_members(destination, &target, &manifest)?;
    files::replace(&target, COMPLETE, sha256(&bytes).to_string().as_bytes())?;
    verify_snapshot(destination)
}

fn copy_member(source: &Dir, target: &Dir, path: &str, artifact: Artifact) -> Result<()> {
    let (parts, leaf) = split(path)?;
    let from = directory(source, &parts, false)?;
    let to = directory(target, &parts, true)?;
    let mut input = files::regular(&from, leaf)?;
    let mut output = files::create_file(&to, leaf)?;
    let (sha256, bytes) = files::stream(&mut input, &mut output, artifact.bytes)?;
    if (Artifact { sha256, bytes }) != artifact {
        return Err(err(
            ErrorCode::HashMismatch,
            "snapshot attributed file changed",
        ));
    }
    output.sync_all().map_err(io_error)?;
    files::sync_directory(&to)
}

pub fn parse_manifest(bytes: &[u8]) -> Result<SnapshotManifest> {
    if bytes.len() > 16 * 1024 * 1024 {
        return Err(err(
            ErrorCode::TooLarge,
            "snapshot manifest exceeds size limit",
        ));
    }
    let parsed: SnapshotManifest = serde_json::from_slice(bytes)
        .map_err(|_| err(ErrorCode::InvalidSchema, "snapshot manifest invalid"))?;
    if parsed.format != "kvalah-storage-snapshot/1"
        || parsed.generation == 0
        || parsed.files.len() > FILE_LIMIT
    {
        return Err(err(
            ErrorCode::InvalidSchema,
            "snapshot version or entry count invalid",
        ));
    }
    let mut paths = BTreeSet::new();
    for file in &parsed.files {
        split(&file.path)?;
        let legal = Store::ALL.iter().any(|s| s.relative_path() == file.path)
            || ROOTS.iter().any(|p| {
                file.path
                    .strip_prefix(p)
                    .is_some_and(|x| x.starts_with('/'))
            });
        if !legal || !paths.insert(file.path.to_lowercase()) || file.artifact.bytes > LIMIT {
            return Err(err(
                ErrorCode::InvalidSchema,
                "unexpected or duplicate snapshot path",
            ));
        }
    }
    Ok(parsed)
}

pub fn verify_snapshot(path: &Path) -> Result<SnapshotManifest> {
    let root = files::root(path)?;
    let bytes = files::read_bounded(&root, MANIFEST, 16 * 1024 * 1024)?;
    if files::read_bounded(&root, COMPLETE, 64)? != sha256(&bytes).to_string().as_bytes() {
        return Err(err(
            ErrorCode::HashMismatch,
            "snapshot completion marker differs",
        ));
    }
    let result = parse_manifest(&bytes)?;
    verify_members(path, &root, &result)?;
    Ok(result)
}

fn verify_members(path: &Path, root: &Dir, result: &SnapshotManifest) -> Result<()> {
    let mut side = BTreeMap::new();
    let mut dbs = BTreeMap::new();
    for file in &result.files {
        if member(root, &file.path)? != file.artifact {
            return Err(err(ErrorCode::HashMismatch, "snapshot member differs"));
        }
        if let Some(store) = Store::ALL
            .into_iter()
            .find(|s| s.relative_path() == file.path)
        {
            let db = ReadOnly::open(&path.join(&file.path))?;
            crate::sqlite::require_integrity(db.connection())?;
            dbs.insert(store, logical_digest(db.connection())?);
        } else {
            side.insert(file.path.clone(), file.artifact);
        }
    }
    if dbs.len() != 4 || dbs != result.logical || hash_state(&dbs, &side)? != result.watermark {
        return Err(err(ErrorCode::HashMismatch, "snapshot watermark differs"));
    }
    Ok(())
}

pub fn restore_snapshot(source: &Path, destination: &Path, backend: Backend) -> Result<Profile> {
    let snapshot = verify_snapshot(source)?;
    // Populate before adding the profile selector. An interrupted restore
    // cannot be mistaken for a writable, authoritative profile.
    crate::fence::create_private_directory(destination)?;
    let from = files::root(source)?;
    let to = files::root(destination)?;
    for file in &snapshot.files {
        copy_member(&from, &to, &file.path, file.artifact)?;
    }
    Profile::initialize_new_dir(destination, backend, Some(snapshot.watermark))
}
