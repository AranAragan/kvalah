use crate::{Observer, Phase, Result, Storage, Store, Ticket, err, sql_error};
use kvalah_core::{DeviceId, ErrorCode, SessionId, Timestamp};
use kvalah_security::ReplayStore;
use rusqlite::{Connection, OptionalExtension, params};

const RETENTION_MS: u64 = 241_000;
const MAX_CLAIMS: i64 = 262_144;

#[derive(Debug, Clone)]
pub enum ReplayContext {
    /// Allows an enrolled pending device, matching session and state routes.
    Enrollment,
    /// Guard the application operation for the current authenticated session.
    Session(SessionId),
}

#[derive(Clone)]
pub struct PersistentReplay {
    storage: Storage,
    context: ReplayContext,
    limit: i64,
}

impl PersistentReplay {
    pub fn new(storage: Storage, context: ReplayContext) -> Self {
        Self {
            storage,
            context,
            limit: MAX_CLAIMS,
        }
    }

    pub fn with_capacity(mut self, limit: u32) -> Self {
        self.limit = i64::from(limit).clamp(1, MAX_CLAIMS);
        self
    }
    /// The clock sample is taken by the single writer in claim order.
    pub fn claim_ordered(
        &self,
        nonce: &str,
        device: &DeviceId,
        clock: impl FnOnce() -> Result<Timestamp> + Send + 'static,
    ) -> Result<Ticket<()>> {
        if nonce.len() != 32
            || !nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(err(ErrorCode::BadSignature, "bad nonce"));
        }
        let nonce = nonce.to_owned();
        let device = device.clone();
        let context = self.context.clone();
        let limit = self.limit;
        self.storage
            .observed_transaction(Store::Coordinator, move |tx, observe| {
                let now = clock()?;
                let expires = now.checked_add(Timestamp::try_from(RETENTION_MS)?)?.get();
                claim(
                    tx,
                    &nonce,
                    &device,
                    now.get(),
                    expires,
                    &context,
                    limit,
                    observe,
                )
            })
    }
}

impl ReplayStore for PersistentReplay {
    fn claim(&self, nonce: &str, device: &DeviceId, now: Timestamp) -> Result<()> {
        self.claim_ordered(nonce, device, move || Ok(now))?.wait()
    }
}

pub(crate) fn setup(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../schema/coordinator-replay.sql"))
        .map_err(sql_error)
}

#[allow(clippy::too_many_arguments)]
fn claim(
    conn: &Connection,
    nonce: &str,
    device: &DeviceId,
    now: u64,
    expires: u64,
    context: &ReplayContext,
    limit: i64,
    observe: &Observer,
) -> Result<()> {
    let registered = conn
        .query_row(
            "SELECT state,session_id FROM devices WHERE id=?",
            [device.as_str()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(sql_error)?;
    let (state, active) =
        registered.ok_or_else(|| err(ErrorCode::Unauthorized, "unknown device"))?;
    match state.as_str() {
        "revoked" => return Err(err(ErrorCode::Revoked, "device access was revoked")),
        "active" | "pending" => (),
        _ => return Err(err(ErrorCode::Unauthorized, "unknown enrollment state")),
    }
    if let ReplayContext::Session(expected) = context {
        if state != "active" {
            return Err(err(
                ErrorCode::PendingApproval,
                "administrator approval required",
            ));
        }
        let active =
            active.ok_or_else(|| err(ErrorCode::SessionRequired, "start a session first"))?;
        if active != expected.as_str() {
            return Err(err(
                ErrorCode::SessionSuperseded,
                "another session is active",
            ));
        }
    }
    let floor: u64 = conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM meta WHERE key='kvalah.rust.replay.floor'",
            [],
            |r| r.get(0),
        )
        .map_err(sql_error)?;
    if now < floor {
        return Err(err(
            ErrorCode::ClockSkew,
            "Coordinator clock moved backwards",
        ));
    }
    conn.execute("DELETE FROM nonces WHERE expires_at<?", [now])
        .map_err(sql_error)?;
    if conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM nonces WHERE nonce=?)",
            [nonce],
            |r| r.get::<_, bool>(0),
        )
        .map_err(sql_error)?
    {
        return Err(err(ErrorCode::Replay, "request replay detected"));
    }
    let count: i64 = conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM meta WHERE key='kvalah.rust.replay.count'",
            [],
            |r| r.get(0),
        )
        .map_err(sql_error)?;
    if count >= limit {
        return Err(err(
            ErrorCode::Unavailable,
            "persistent replay capacity reached",
        ));
    }
    conn.execute(
        "INSERT INTO nonces(nonce,device_id,expires_at) VALUES(?,?,?)",
        params![nonce, device.as_str(), expires],
    )
    .map_err(sql_error)?;
    observe(Phase::AfterInsert)
}
