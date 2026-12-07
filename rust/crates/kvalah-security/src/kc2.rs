use crate::{PublicIdentity, ReplayStore, err};
use kvalah_core::{DeviceId, ErrorCode, Result, SessionId, Sha256Digest, Timestamp};
use kvalah_protocol::{
    hash::sha256,
    signing::{coordinator_request_target, kc2_signing_bytes},
};
use serde::Deserialize;

pub const SKEW_MS: u64 = 120_000;
pub const NONCE_TTL_MS: u64 = 2 * SKEW_MS + 1_000;
const MAX_TARGET: usize = 8 * 1024;
const MAX_METHOD: usize = 32;
const MAX_BODY: usize = 8 * 1024 * 1024;

fn valid_nonce(nonce: &str) -> bool {
    nonce.len() == 32
        && nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn check_target(target: &str) -> Result<()> {
    if target.len() > MAX_TARGET {
        return Err(err(ErrorCode::TooLarge));
    }
    if !target.starts_with("/v2/")
        || target
            .bytes()
            .any(|b| b.is_ascii_control() || b == b'\\' || b == b'#')
    {
        return Err(err(ErrorCode::InvalidSchema));
    }
    if !coordinator_request_target(target)?.starts_with("/v2/") {
        return Err(err(ErrorCode::ForbiddenScope));
    }
    Ok(())
}

fn check_method(method: &str) -> Result<()> {
    if method.is_empty()
        || method.len() > MAX_METHOD
        || !method
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    {
        return Err(err(ErrorCode::InvalidSchema));
    }
    Ok(())
}

/// Strict parser for the canonical seven-line KC2 preimage. No trailing LF.
#[derive(Debug)]
pub struct Kc2Message<'a> {
    pub method: &'a str,
    pub target: &'a str,
    pub body_hash: Sha256Digest,
    pub timestamp: Timestamp,
    pub nonce: &'a str,
    pub device: DeviceId,
}

pub fn parse_kc2_message(input: &[u8]) -> Result<Kc2Message<'_>> {
    if input.len() > MAX_TARGET + 320 {
        return Err(err(ErrorCode::TooLarge));
    }
    let mut parts = std::str::from_utf8(input)
        .map_err(|_| err(ErrorCode::InvalidSchema))?
        .split('\n');
    let mut next = || parts.next().ok_or_else(|| err(ErrorCode::InvalidSchema));
    if next()? != "KC2" {
        return Err(err(ErrorCode::InvalidSchema));
    }
    let method = next()?;
    check_method(method)?;
    if method.bytes().any(|b| b.is_ascii_lowercase()) {
        return Err(err(ErrorCode::InvalidSchema));
    }
    let target = next()?;
    check_target(target)?;
    if coordinator_request_target(target)? != target {
        return Err(err(ErrorCode::InvalidSchema));
    }
    let body_hash = next()?.parse()?;
    let raw_ts = next()?;
    let ts: u64 = raw_ts.parse().map_err(|_| err(ErrorCode::ClockSkew))?;
    if ts.to_string() != raw_ts {
        return Err(err(ErrorCode::ClockSkew));
    }
    let timestamp = Timestamp::try_from(ts)?;
    let nonce = next()?;
    if !valid_nonce(nonce) {
        return Err(err(ErrorCode::BadSignature));
    }
    let device = next()?.parse()?;
    if parts.next().is_some() {
        return Err(err(ErrorCode::InvalidSchema));
    }
    Ok(Kc2Message {
        method,
        target,
        body_hash,
        timestamp,
        nonce,
        device,
    })
}

pub struct Kc2Request<'a> {
    pub method: &'a str,
    pub target: &'a str,
    pub body: &'a [u8],
    pub timestamp: Timestamp,
    pub nonce: &'a str,
    pub device: &'a DeviceId,
}

/// Parse the actual HTTPS v2 authentication headers. The transport must pass
/// repeated fields separately or reject them while decoding the HTTP head.
pub struct Kc2Headers<'a> {
    pub device: DeviceId,
    pub timestamp: Timestamp,
    pub nonce: &'a str,
    pub signature: &'a str,
}

impl<'a> Kc2Headers<'a> {
    pub fn parse(headers: &[(&str, &'a str)]) -> Result<Self> {
        if headers.len() > 40 {
            return Err(err(ErrorCode::TooLarge));
        }
        let field = |wanted: &str| {
            let mut matches = headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case(wanted));
            let value = matches.next().map(|(_, value)| *value);
            if matches.next().is_some() {
                Err(err(ErrorCode::BadSignature))
            } else {
                Ok(value)
            }
        };
        let device = field("x-kc-device")?
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .ok_or_else(|| err(ErrorCode::Unauthorized))?
            .parse()?;
        let signature = field("x-kc-sig")?
            .filter(|s| !s.is_empty())
            .ok_or_else(|| err(ErrorCode::Unauthorized))?;
        if signature.len() != 88 {
            return Err(err(ErrorCode::BadSignature));
        }
        let text = field("x-kc-ts")?.ok_or_else(|| err(ErrorCode::ClockSkew))?;
        let timestamp = if text.len() <= 16 {
            text.parse::<u64>()
                .ok()
                .filter(|v| v.to_string() == text)
                .and_then(|n| Timestamp::try_from(n).ok())
        } else {
            None
        }
        .ok_or_else(|| err(ErrorCode::ClockSkew))?;
        let nonce = field("x-kc-nonce")?
            .filter(|s| valid_nonce(s))
            .ok_or_else(|| err(ErrorCode::BadSignature))?;
        Ok(Self {
            device,
            timestamp,
            nonce,
            signature,
        })
    }

    pub fn request<'b>(
        &'b self,
        method: &'b str,
        target: &'b str,
        body: &'b [u8],
    ) -> Kc2Request<'b> {
        Kc2Request {
            method,
            target,
            body,
            device: &self.device,
            timestamp: self.timestamp,
            nonce: self.nonce,
        }
    }
}

pub struct RegisteredDevice<'a> {
    pub id: &'a DeviceId,
    pub key: &'a PublicIdentity,
}

pub struct AuthenticatedRequest<'a> {
    body: &'a [u8],
    target: &'a str,
    device: &'a DeviceId,
}

impl AuthenticatedRequest<'_> {
    pub fn device(&self) -> &DeviceId {
        self.device
    }

    /// For endpoints that require an active session, consume only the session
    /// ID contained in the actual authenticated body.
    pub fn check_session(&self, active: Option<&SessionId>) -> Result<()> {
        #[derive(Deserialize)]
        struct Session {
            session_id: Option<SessionId>,
        }
        let active = active.ok_or_else(|| err(ErrorCode::SessionRequired))?;
        let msg: Session =
            serde_json::from_slice(self.body).map_err(|_| err(ErrorCode::InvalidSchema))?;
        if msg.session_id.as_ref() != Some(active) {
            return Err(err(ErrorCode::SessionSuperseded));
        }
        Ok(())
    }

    /// Binary part uploads carry session_id in the signed request target,
    /// following URLSearchParams.get (first occurrence).
    pub fn check_query_session(&self, active: Option<&SessionId>) -> Result<()> {
        let active = active.ok_or_else(|| err(ErrorCode::SessionRequired))?;
        let canonical = coordinator_request_target(self.target)?;
        let query = canonical.split_once('?').map_or("", |(_, query)| query);
        let id = url::form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == "session_id");
        if id.as_ref().map(|(_, v)| v.as_ref()) != Some(active.as_str()) {
            return Err(err(ErrorCode::SessionSuperseded));
        }
        Ok(())
    }
}

impl<'a> Kc2Request<'a> {
    fn check_fields(&self) -> Result<()> {
        check_method(self.method)?;
        check_target(self.target)?;
        if !valid_nonce(self.nonce) {
            return Err(err(ErrorCode::BadSignature));
        }
        if self.body.len() > MAX_BODY {
            return Err(err(ErrorCode::TooLarge));
        }
        Ok(())
    }

    // Node Worker signs the literal outgoing target. The Coordinator uses its
    // WHATWG-parsed pathname+search, so callers should send canonical targets.
    pub fn signing_bytes(&self) -> Result<Vec<u8>> {
        self.check_fields()?;
        Ok(format!(
            "KC2\n{}\n{}\n{}\n{}\n{}\n{}",
            self.method.to_ascii_uppercase(),
            self.target,
            sha256(self.body),
            self.timestamp.get(),
            self.nonce,
            self.device
        )
        .into_bytes())
    }

    pub fn authenticate(
        &self,
        signature: &str,
        device: RegisteredDevice<'_>,
        now: Timestamp,
        store: &impl ReplayStore,
    ) -> Result<AuthenticatedRequest<'a>> {
        if signature.is_empty() || device.id != self.device {
            return Err(err(ErrorCode::Unauthorized));
        }
        if self.timestamp.get().abs_diff(now.get()) > SKEW_MS {
            return Err(err(ErrorCode::ClockSkew));
        }
        self.check_fields()?;
        let preimage = kc2_signing_bytes(
            self.method,
            self.target,
            self.body,
            self.timestamp,
            self.nonce,
            self.device,
        )?;
        device.key.verify(&preimage, signature)?;
        store.claim(self.nonce, self.device, now)?;
        Ok(AuthenticatedRequest {
            body: self.body,
            target: self.target,
            device: self.device,
        })
    }
}
