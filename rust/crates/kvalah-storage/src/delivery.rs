//! Wire bindings for read-only Storage assignments sent to an enrolled Worker.
use crate::{Result, StreamLayout, err};
use kvalah_core::{AssignmentId, DeviceId, ErrorCode, SessionId, Sha256Digest};
use serde::{Deserialize, Serialize};

pub const FEATURE: &str = "storage-delivery-v1";
pub const BASE: &str = "/v2/storage";
pub const FORMAT: &str = "kvalah-expert-fusion/v1";
pub const JOB_KIND: &str = "storage-assignment";
pub const GRANT_KIND: &str = "storage-assignment-read";
pub const MAX_BYTES: u64 = 2 << 30;
pub const MAX_GRANT_MS: u64 = 120_000;
pub const MAX_LEASE_MS: u64 = 240_000;
pub const MAX_JOB_MS: u64 = 4 * 60 * 60 * 1000;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub id: AssignmentId,
    pub device: DeviceId,
    pub device_key: Sha256Digest,
    pub project: String,
    /// SHA-256 of the enrolled Coordinator's TLS certificate.
    pub peer: Sha256Digest,
    pub artifact: Sha256Digest,
    pub layout: Sha256Digest,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub binding: Binding,
    pub first_lease_expires: u64,
    pub deadline: u64,
    pub layout: StreamLayout,
}

impl Job {
    pub fn validate(&self) -> Result<()> {
        if self.layout.bytes > MAX_BYTES
            || self.layout.sha256 != self.binding.artifact
            || self.layout.digest()? != self.binding.layout
            || self.first_lease_expires == 0
            || self.first_lease_expires > self.deadline
        {
            return Err(err(
                ErrorCode::ForbiddenScope,
                "invalid Storage assignment scope",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub binding: Binding,
    pub session: SessionId,
    /// Moves only when the assignment changes to a replacement session.
    pub generation: u64,
    /// Increases with each issuance. An in-flight part retains its own expiry.
    pub sequence: u64,
    pub issued: u64,
    pub expires: u64,
    pub lease_expires: u64,
}

impl Grant {
    pub fn validate(&self, now: u64, deadline: u64) -> Result<()> {
        if self.generation == 0
            || self.sequence == 0
            || self.issued > now
            || self.expires > self.lease_expires
            || self.lease_expires > deadline
            || !(1..=MAX_GRANT_MS).contains(&self.expires.saturating_sub(self.issued))
            || !(1..=MAX_LEASE_MS).contains(&self.lease_expires.saturating_sub(self.issued))
        {
            return Err(err(
                ErrorCode::ForbiddenScope,
                "invalid Storage grant lifetime",
            ));
        }
        if now >= self.expires {
            return Err(err(ErrorCode::LeaseExpired, "Storage grant expired"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub grant_ms: u64,
    pub lease_ms: u64,
    pub job_ms: u64,
}

impl Window {
    pub fn validate(self) -> Result<()> {
        if !(1_000..=MAX_GRANT_MS).contains(&self.grant_ms)
            || !(self.grant_ms..=MAX_LEASE_MS).contains(&self.lease_ms)
            || !(self.lease_ms..=MAX_JOB_MS).contains(&self.job_ms)
        {
            return Err(err(ErrorCode::InvalidSchema, "invalid Storage deadlines"));
        }
        Ok(())
    }
}
