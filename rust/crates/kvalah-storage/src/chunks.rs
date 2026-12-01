use crate::{Artifact, Result, Storage, Store, Ticket, err, sql_error};
use kvalah_core::{DeviceId, ErrorCode, SessionId, Sha256Digest, Timestamp};
use kvalah_protocol::hash::sha256;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::io::{self, Read};

const MAX_UPDATE: u64 = 8 * 1024 * 1024;
const CHUNK_SIZES: [u64; 5] = [256 << 10, 512 << 10, 1 << 20, 2 << 20, 4 << 20];

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChunkPlan {
    pub artifact: Artifact,
    pub chunk_bytes: u64,
}

impl ChunkPlan {
    pub fn count(self) -> Result<u64> {
        if self.artifact.bytes == 0
            || self.artifact.bytes > MAX_UPDATE
            || !CHUNK_SIZES.contains(&self.chunk_bytes)
        {
            return Err(err(
                ErrorCode::InvalidSchema,
                "invalid update transfer size",
            ));
        }
        Ok(self.artifact.bytes.div_ceil(self.chunk_bytes))
    }
    pub fn part_length(self, index: u64) -> Result<u64> {
        if index >= self.count()? {
            return Err(err(ErrorCode::InvalidSchema, "invalid update chunk index"));
        }
        Ok((self.artifact.bytes - index * self.chunk_bytes).min(self.chunk_bytes))
    }
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > 4096 {
            return Err(err(
                ErrorCode::TooLarge,
                "chunk request metadata exceeds its limit",
            ));
        }
        let plan: Self = serde_json::from_slice(bytes)
            .map_err(|_| err(ErrorCode::InvalidSchema, "invalid chunk metadata"))?;
        plan.count()?;
        Ok(plan)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ChunkProgress {
    pub upload_id: String,
    pub chunk_bytes: u64,
    pub received: Vec<u64>,
    pub missing: Vec<u64>,
}

#[derive(Clone)]
pub struct Chunks(Storage);

impl Chunks {
    pub fn new(storage: Storage) -> Self {
        Self(storage)
    }

    pub fn begin(
        &self,
        id: String,
        device: DeviceId,
        session: SessionId,
        now: Timestamp,
        chunk_bytes: u64,
    ) -> Result<Ticket<ChunkProgress>> {
        self.0.transaction(Store::Coordinator,move|tx|{
            let (artifact, deadline)=authorize(tx,&id,&device,&session,now)?;
            ChunkPlan{artifact,chunk_bytes}.count()?;
            tx.execute("DELETE FROM upload_chunks WHERE update_id IN (SELECT update_id FROM upload_sessions WHERE expires_at<=?)",[now.get()]).map_err(sql_error)?;
            tx.execute("DELETE FROM upload_sessions WHERE expires_at<=?",[now.get()]).map_err(sql_error)?;
            if lookup(tx,&id)?.is_none() {
                let (total,mine):(u64,u64)=tx.query_row("SELECT count(*),count(CASE WHEN device_id=? THEN 1 END) FROM upload_sessions",
                    [device.as_str()],|r|Ok((r.get(0)?,r.get(1)?))).map_err(sql_error)?;
                if total>=32 || mine>=2 {return Err(err(ErrorCode::RateLimited,"partial upload quota reached"));}
                tx.execute("INSERT INTO upload_sessions VALUES(?,?,?,?)",params![id,device.as_str(),chunk_bytes,deadline]).map_err(sql_error)?;
            }
            progress(tx,&id,artifact)
        })
    }

    pub fn put(&self, put: ChunkPart) -> Result<Ticket<ChunkProgress>> {
        if put.data.len() > 4 * 1024 * 1024 {
            return Err(err(ErrorCode::TooLarge, "update chunk exceeds its limit"));
        }
        self.0.transaction(Store::Coordinator, move |tx| {
            let ChunkPart {
                id,
                device,
                session,
                now,
                index,
                hash,
                data,
            } = put;
            let (artifact, _) = authorize(tx, &id, &device, &session, now)?;
            let plan = ChunkPlan {
                artifact,
                chunk_bytes: active(tx, &id, now)?,
            };
            if data.len() as u64 != plan.part_length(index)? {
                return Err(err(
                    ErrorCode::InvalidSchema,
                    "incorrect update chunk length",
                ));
            }
            if sha256(&data) != hash {
                return Err(err(ErrorCode::ChunkRetry, "chunk digest differs"));
            }
            let previous = tx
                .query_row(
                    "SELECT digest FROM upload_chunks WHERE update_id=? AND idx=?",
                    params![id, index],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(sql_error)?;
            let hash = hash.to_string();
            match previous {
                Some(previous) if previous != hash => {
                    return Err(err(
                        ErrorCode::DuplicateDifferent,
                        "chunk differs from stored part",
                    ));
                }
                Some(_) => (),
                None => {
                    tx.execute(
                        "INSERT INTO upload_chunks VALUES(?,?,?,?)",
                        params![id, index, hash, data],
                    )
                    .map_err(sql_error)?;
                }
            }
            progress(tx, &id, artifact)
        })
    }

    /// Store uploaded bytes and retire the partial upload atomically with the
    /// SQLite reference. Tensor acceptance and aggregate commit are separate.
    pub fn complete(
        &self,
        id: String,
        device: DeviceId,
        session: SessionId,
        now: Timestamp,
    ) -> Result<Ticket<Result<Artifact>>> {
        self.0.complete_chunks(id, device, session, now, None)
    }

    pub fn complete_with_schema(
        &self,
        id: String,
        device: DeviceId,
        session: SessionId,
        now: Timestamp,
        schema: Vec<kvalah_protocol::tensors::TensorSpec>,
    ) -> Result<Ticket<Result<Artifact>>> {
        self.0
            .complete_chunks(id, device, session, now, Some(schema))
    }
}

pub struct ChunkPart {
    pub id: String,
    pub device: DeviceId,
    pub session: SessionId,
    pub now: Timestamp,
    pub index: u64,
    pub hash: Sha256Digest,
    pub data: Vec<u8>,
}

pub(crate) fn authorize(
    conn: &Connection,
    id: &str,
    device: &DeviceId,
    session: &SessionId,
    now: Timestamp,
) -> Result<(Artifact, u64)> {
    if id.is_empty() || id.len() > 128 {
        return Err(err(ErrorCode::InvalidSchema, "invalid upload identity"));
    }
    let state = conn
        .query_row(
            "SELECT state,session_id FROM devices WHERE id=?",
            [device.as_str()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(sql_error)?;
    let (state, active) = state.ok_or_else(|| err(ErrorCode::Unauthorized, "unknown device"))?;
    match state.as_str() {
        "active" => (),
        "revoked" => return Err(err(ErrorCode::Revoked, "device revoked")),
        _ => return Err(err(ErrorCode::PendingApproval, "device approval required")),
    }
    match active {
        None => return Err(err(ErrorCode::SessionRequired, "a session is required")),
        Some(active) if active != session.as_str() => {
            return Err(err(
                ErrorCode::SessionSuperseded,
                "session does not own update",
            ));
        }
        _ => (),
    }
    let row=conn.query_row("SELECT u.device_id,u.state,u.payload_sha,u.bytes,t.lease_expires_at,t.state,r.deadline_at
        FROM updates u JOIN tasks t USING(task_id) JOIN assignments a ON a.id=t.assignment_id
        JOIN rounds r ON r.experiment_id=a.experiment_id AND r.idx=a.round_idx AND r.attempt=a.round_attempt WHERE u.update_id=?",[id],
        |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,u64>(3)?,r.get::<_,u64>(4)?,r.get::<_,String>(5)?,r.get::<_,u64>(6)?)))
        .optional().map_err(sql_error)?;
    let (owner, state, hash, bytes, lease, task_state, deadline) =
        row.ok_or_else(|| err(ErrorCode::NotFound, "unknown update"))?;
    if owner != device.as_str() {
        return Err(err(ErrorCode::NotOwner, "another Worker owns the transfer"));
    }
    if state != "declared" {
        return Err(err(
            ErrorCode::InvalidTransition,
            "upload is no longer in declared state",
        ));
    }
    if now.get() >= deadline.min(lease) || task_state != "leased" {
        return Err(err(ErrorCode::LeaseExpired, "upload lease has expired"));
    }
    Ok((
        Artifact {
            sha256: hash.parse()?,
            bytes,
        },
        deadline,
    ))
}

fn lookup(conn: &Connection, id: &str) -> Result<Option<(u64, u64)>> {
    conn.query_row(
        "SELECT chunk_bytes,expires_at FROM upload_sessions WHERE update_id=?",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .map_err(sql_error)
}

pub(crate) fn active(conn: &Connection, id: &str, now: Timestamp) -> Result<u64> {
    let (chunk, expiry) =
        lookup(conn, id)?.ok_or_else(|| err(ErrorCode::InvalidTransition, "begin upload first"))?;
    if now.get() >= expiry {
        return Err(err(ErrorCode::LeaseExpired, "upload session expired"));
    }
    Ok(chunk)
}

pub(crate) fn progress(conn: &Connection, id: &str, artifact: Artifact) -> Result<ChunkProgress> {
    let (chunk_bytes, _) =
        lookup(conn, id)?.ok_or_else(|| err(ErrorCode::InvalidTransition, "begin upload first"))?;
    let count = ChunkPlan {
        artifact,
        chunk_bytes,
    }
    .count()?;
    let mut stmt = conn
        .prepare("SELECT idx FROM upload_chunks WHERE update_id=? ORDER BY idx LIMIT 33")
        .map_err(sql_error)?;
    let received = stmt
        .query_map([id], |r| r.get::<_, u64>(0))
        .map_err(sql_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql_error)?;
    if received.iter().any(|&i| i >= count) {
        return Err(err(
            ErrorCode::HashMismatch,
            "stored chunk index exceeds plan",
        ));
    }
    let missing = (0..count)
        .filter(|i| received.binary_search(i).is_err())
        .collect();
    Ok(ChunkProgress {
        upload_id: id.into(),
        chunk_bytes,
        received,
        missing,
    })
}

fn part(conn: &Connection, id: &str, index: u64, plan: ChunkPlan) -> Result<Vec<u8>> {
    let size = plan.part_length(index)?;
    let (hash,bytes)=conn.query_row("SELECT digest,CASE WHEN length(data)=? THEN data END FROM upload_chunks WHERE update_id=? AND idx=?",params![size,id,index],
        |r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<Vec<u8>>>(1)?))).map_err(sql_error)?;
    let bytes = bytes.ok_or_else(|| err(ErrorCode::ChunkRetry, "saved chunk length differs"))?;
    if sha256(&bytes).to_string() != hash {
        return Err(err(ErrorCode::ChunkRetry, "saved chunk digest differs"));
    }
    Ok(bytes)
}

pub(crate) fn damaged(conn: &Connection, id: &str, plan: ChunkPlan) -> Result<Vec<u64>> {
    let mut bad = Vec::new();
    for index in 0..plan.count()? {
        match part(conn, id, index, plan) {
            Ok(_) => (),
            Err(e) if e.code == ErrorCode::ChunkRetry => bad.push(index),
            Err(e) => return Err(e),
        }
    }
    Ok(bad)
}

pub(crate) struct ChunkReader<'a> {
    conn: &'a Connection,
    id: &'a str,
    plan: ChunkPlan,
    index: u64,
    offset: usize,
    data: Vec<u8>,
}
impl<'a> ChunkReader<'a> {
    pub(crate) fn new(conn: &'a Connection, id: &'a str, plan: ChunkPlan) -> Self {
        Self {
            conn,
            id,
            plan,
            index: 0,
            offset: 0,
            data: Vec::new(),
        }
    }
}
impl Read for ChunkReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.offset == self.data.len() {
            let count = self.plan.count().map_err(io::Error::other)?;
            if self.index == count {
                return Ok(0);
            }
            self.data =
                part(self.conn, self.id, self.index, self.plan).map_err(io::Error::other)?;
            self.offset = 0;
            self.index += 1;
        }
        let size = buf.len().min(self.data.len() - self.offset);
        buf[..size].copy_from_slice(&self.data[self.offset..self.offset + size]);
        self.offset += size;
        Ok(size)
    }
}
