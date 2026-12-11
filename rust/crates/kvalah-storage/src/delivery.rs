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
const MAX_SIGNED_PARTS: u64 = 4096;
const PROBE_PART_BYTES: u64 = 64 << 10;

/// Fixed working allowance plus the copies belonging to one in-flight part.
pub fn part_buffer_bytes(chunk_bytes: u64) -> u64 {
    (8 << 20) + 4 * chunk_bytes
}

pub fn part_time_ms(bytes: u64, bytes_per_second: u64, overhead_ms: u64) -> u64 {
    bytes
        .saturating_mul(1000)
        .div_ceil(bytes_per_second.max(1))
        .saturating_add(overhead_ms)
}

/// Plan before publishing the digest. The estimate is a conservative useful
/// goodput, and the allowance leaves time for reconnect/verification.
pub fn planned_chunk(
    bytes: u64,
    window: Window,
    goodput_bytes_s: Option<u64>,
    ceiling_bytes_s: Option<u64>,
    overhead_ms: u64,
) -> Result<u64> {
    window.validate()?;
    if bytes == 0 || bytes > MAX_BYTES || goodput_bytes_s == Some(0) || ceiling_bytes_s == Some(0) {
        return Err(err(ErrorCode::InvalidSchema, "invalid Storage part plan"));
    }
    let rate_bound = goodput_bytes_s.into_iter().chain(ceiling_bytes_s).min();
    let width = crate::stream_store::ALLOWED_PART_BYTES
        .into_iter()
        .rev()
        .find(|&chunk| {
            bytes.div_ceil(chunk) <= MAX_SIGNED_PARTS
                && (goodput_bytes_s.is_some() || chunk <= PROBE_PART_BYTES)
                && rate_bound.is_none_or(|rate| {
                    part_time_ms(bytes.min(chunk), rate, overhead_ms) < window.grant_ms / 2
                })
        });
    width.ok_or_else(|| {
        err(
            ErrorCode::Conflict,
            "No bounded Storage layout fits the transfer estimate. Measure a small artifact first, or choose another authorized window.",
        )
    })
}

/// A cap can prove impossibility, without claiming the network attains it.
pub fn enforce_part_ceiling(bytes: u64, window_ms: u64, ceiling: Option<u64>) -> Result<()> {
    if ceiling.is_some_and(|rate| part_time_ms(bytes, rate, 0) >= window_ms) {
        return Err(err(
            ErrorCode::Conflict,
            "The immutable Storage part cannot fit the read window at the sender rate limit",
        ));
    }
    Ok(())
}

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

#[cfg(test)]
mod part_tests {
    use super::*;

    #[test]
    fn a_fixed_layout_can_be_impossible_even_with_the_maximum_grant() {
        assert_eq!(part_time_ms(1 << 20, 6_560, 0), 159_844);
        assert_eq!(
            enforce_part_ceiling(1 << 20, MAX_GRANT_MS, Some(6_560))
                .unwrap_err()
                .code,
            ErrorCode::Conflict
        );
        assert!(enforce_part_ceiling(64 << 10, 10_000, Some(6_560)).is_ok());
        assert!(enforce_part_ceiling(64 << 10, 9_990, Some(6_560)).is_err());
    }

    #[test]
    fn planning_reserves_time_and_bounds_the_signed_part_count() {
        let window = Window {
            grant_ms: 25_000,
            lease_ms: 40_000,
            job_ms: 270_000,
        };
        assert_eq!(
            planned_chunk(1 << 20, window, Some(5_000), None, 500).unwrap(),
            32 << 10
        );
        assert_eq!(
            planned_chunk(1 << 20, window, None, None, 500).unwrap(),
            PROBE_PART_BYTES
        );
        assert_eq!(
            planned_chunk(MAX_BYTES, window, None, None, 500)
                .unwrap_err()
                .code,
            ErrorCode::Conflict
        );
    }

    #[test]
    fn unknown_goodput_probes_a_smaller_part_under_a_known_ceiling() {
        let window = Window {
            grant_ms: 8_000,
            lease_ms: 12_000,
            job_ms: 20_000,
        };
        assert_eq!(part_time_ms(16 << 10, 6_560, 500), 2_998);
        assert_eq!(
            planned_chunk(1 << 20, window, None, Some(6_560), 500).unwrap(),
            16 << 10
        );
        let short = Window {
            grant_ms: 2_000,
            ..window
        };
        assert_eq!(
            planned_chunk(1 << 20, short, None, Some(6_560), 500)
                .unwrap_err()
                .code,
            ErrorCode::Conflict
        );
    }
}
