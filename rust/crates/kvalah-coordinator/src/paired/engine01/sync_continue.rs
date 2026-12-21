//! Inspect the next synchronous assignment against a Coordinator-accepted checkpoint.
//! Admission is read-only and does not carry, mix or apply optimizer state.
use super::super::{ensure, hash, io};
use super::adam::BYTES;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

pub const FIRST: &str = "kvalah.en.a0-checkpoint/1";
pub const CONTINUE: &str = "kvalah.en.a0-continue/2";

fn zero_digest() -> &'static str {
    static CELL: OnceLock<String> = OnceLock::new();
    CELL.get_or_init(|| hash(&vec![0u8; BYTES]))
}

fn hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn require_first_parent(claimed: &str) -> io::Result<()> {
    ensure(
        claimed == zero_digest(),
        "A0 first step parent must be the zero-buffer digest",
    )
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Moments {
    pub owner: String,
    pub first: String,
    pub second: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: String,
    pub checkpoint: String,
    pub parent: String,
    pub participant: String,
    pub cohort: String,
    pub round: u64,
    pub issued: u64,
    pub expires: u64,
    pub steps: u32,
    pub moments: Option<Moments>,
}

/// Constructed by the Coordinator consumer from a verified, durable accept record.
/// A local candidate or an isolated participant's receipt cannot produce this record.
pub struct AcceptedCheckpoint {
    pub round: u64,
    pub checkpoint: String,
    pub child: String,
    pub cohort: String,
    pub participants: [String; 3],
    pub accepted_at: u64,
    pub moments: Vec<Moments>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Admission {
    pub version: &'static str,
    pub round: u64,
    pub checkpoint: String,
    pub parent: String,
    pub participant: String,
    pub apply: bool,
    pub gpu_dispatched: bool,
    pub moments_mixed: bool,
    pub new_local_step: bool,
}

pub fn validate_request(request: &Request) -> io::Result<()> {
    ensure(
        request.version == CONTINUE
            && hex64(&request.checkpoint)
            && hex64(&request.parent)
            && request.parent != zero_digest()
            && hex64(&request.participant)
            && hex64(&request.cohort)
            && request.round > 1
            && (1..=120).contains(&request.expires.saturating_sub(request.issued))
            && request.steps == 1
            && request.moments.as_ref().is_none_or(|moments| {
                moments.owner == request.participant
                    && hex64(&moments.first)
                    && hex64(&moments.second)
            }),
        "invalid A0 continuation assignment",
    )
}

pub fn admit(
    request: &Request,
    accepted: &AcceptedCheckpoint,
    now: u64,
    consent_expires: u64,
) -> io::Result<Admission> {
    validate_request(request)?;
    ensure(
        accepted.round.checked_add(1) == Some(request.round)
            && accepted.round > 0
            && request.checkpoint == accepted.checkpoint
            && request.parent == accepted.child
            && request.cohort == accepted.cohort
            && accepted.participants.contains(&request.participant)
            && accepted.accepted_at > 0
            && accepted.accepted_at <= request.issued
            && request.issued <= now
            && now < request.expires
            && request.expires <= consent_expires
            && request
                .moments
                .as_ref()
                .is_none_or(|claim| accepted.moments.contains(claim)),
        "A0 continuation does not match a live assignment from the accepted checkpoint",
    )?;
    Ok(Admission {
        version: CONTINUE,
        round: request.round,
        checkpoint: request.checkpoint.clone(),
        parent: request.parent.clone(),
        participant: request.participant.clone(),
        apply: false,
        gpu_dispatched: false,
        moments_mixed: false,
        new_local_step: request.moments.is_none(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Request, AcceptedCheckpoint) {
        let owner = "cd".repeat(32);
        let accepted = AcceptedCheckpoint {
            checkpoint: "34".repeat(32),
            child: "ab".repeat(32),
            cohort: "ef".repeat(32),
            participants: [owner.clone(), "01".repeat(32), "23".repeat(32)],
            round: 1,
            accepted_at: 100,
            moments: vec![Moments {
                owner: owner.clone(),
                first: "11".repeat(32),
                second: "22".repeat(32),
            }],
        };
        let request = Request {
            version: CONTINUE.into(),
            checkpoint: accepted.checkpoint.clone(),
            parent: accepted.child.clone(),
            participant: owner,
            cohort: accepted.cohort.clone(),
            round: 2,
            issued: 101,
            expires: 180,
            steps: 1,
            moments: None,
        };
        (request, accepted)
    }

    #[test]
    fn a0_first_parent_remains_zero() {
        assert!(require_first_parent(zero_digest()).is_ok());
        assert!(require_first_parent(&"01".repeat(32)).is_err());
    }

    #[test]
    fn continuation_matches_the_checkpoint_and_checks_job_time() {
        let (request, mut accepted) = fixture();
        let admitted = admit(&request, &accepted, 108, 190).unwrap();
        assert_eq!(admitted.round, 2);
        assert!(!admitted.apply && !admitted.gpu_dispatched && !admitted.moments_mixed);
        assert!(admitted.new_local_step);
        for (now, permit) in [(100, 190), (180, 190), (109, 179)] {
            assert!(admit(&request, &accepted, now, permit).is_err());
        }
        let mut changed = request.clone();
        changed.round = 3;
        assert!(admit(&changed, &accepted, 108, 190).is_err());
        changed = request.clone();
        changed.parent = "00".repeat(32);
        assert!(admit(&changed, &accepted, 108, 190).is_err());
        changed = request.clone();
        changed.cohort = "88".repeat(32);
        assert!(admit(&changed, &accepted, 108, 190).is_err());
        changed = request.clone();
        changed.checkpoint = "61".repeat(32);
        assert!(admit(&changed, &accepted, 108, 190).is_err());
        changed.moments = accepted.moments.first().cloned();
        changed.checkpoint = accepted.checkpoint.clone();
        assert!(!admit(&changed, &accepted, 108, 190).unwrap().new_local_step);
        changed.moments.as_mut().unwrap().owner = "01".repeat(32);
        assert!(admit(&changed, &accepted, 108, 190).is_err());
        changed.moments.as_mut().unwrap().owner = request.participant.clone();
        accepted.moments.clear();
        assert!(admit(&changed, &accepted, 108, 190).is_err());
    }
}
