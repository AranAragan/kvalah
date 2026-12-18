//! Synchronous continuation after the accepted A0 checkpoint.
//! The first step still requires the digest of a zero buffer. A later step
//! requires that exact parent digest to be the child of the last accepted
//! checkpoint. Adam moments stay with the participant who owns them.
//! Admission does not apply an update and does not dispatch a GPU.
use super::super::{ensure, hash, io};
use super::adam::BYTES;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

pub const FIRST: &str = "kvalah.en.a0-checkpoint/1";
pub const CONTINUE: &str = "kvalah.en.a0-continue/1";

fn zero_digest() -> &'static str {
    static CELL: OnceLock<String> = OnceLock::new();
    CELL.get_or_init(|| hash(&vec![0u8; BYTES]))
}

fn hex64(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The A0 parent must be the SHA-256 of the zero buffer, not a digest of the same length.
pub fn require_first_parent(claimed: &str) -> io::Result<()> {
    ensure(
        claimed == zero_digest(),
        "A0 first step parent must be the zero-buffer digest",
    )
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: String,
    pub parent: String,
    pub sealed_child: String,
    pub participant: String,
    pub moments_owner: String,
    pub cohort: String,
    pub generation: u64,
    pub previous_generation: u64,
    pub issued: u64,
    pub expires: u64,
    pub fresh: bool,
    pub steps: u32,
    pub carry_moments: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Admission {
    pub version: &'static str,
    pub parent: String,
    pub participant: String,
    pub apply: bool,
    pub gpu_dispatched: bool,
    pub moments_mixed: bool,
    pub new_local_step: bool,
}

/// Admit the next synchronous step from the last accepted non-zero checkpoint.
pub fn admit(request: &Request) -> io::Result<Admission> {
    let zero = zero_digest();
    ensure(
        request.version == CONTINUE
            && hex64(&request.parent)
            && request.parent == request.sealed_child
            && request.parent != zero
            && hex64(&request.participant)
            && request.participant == request.moments_owner
            && hex64(&request.cohort)
            && request.generation > request.previous_generation
            && request.previous_generation > 0
            && request.fresh
            && request.expires > request.issued
            && request.expires - request.issued <= 120
            && request.steps == 1,
        "A0 continuation rejected",
    )?;
    Ok(Admission {
        version: CONTINUE,
        parent: request.parent.clone(),
        participant: request.participant.clone(),
        apply: false,
        gpu_dispatched: false,
        moments_mixed: false,
        new_local_step: !request.carry_moments,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Request {
        let parent = "ab".repeat(32);
        Request {
            version: CONTINUE.into(),
            parent: parent.clone(),
            sealed_child: parent,
            participant: "cd".repeat(32),
            moments_owner: "cd".repeat(32),
            cohort: "ef".repeat(32),
            generation: 4,
            previous_generation: 3,
            issued: 1_000,
            expires: 1_100,
            fresh: true,
            steps: 1,
            carry_moments: false,
        }
    }

    #[test]
    fn first_step_is_the_zero_buffer_not_a_digest_length() {
        let zero = zero_digest();
        assert_eq!(zero.len(), 64);
        require_first_parent(zero).unwrap();
        let mut same_length = zero.to_owned();
        let last = same_length.pop().unwrap();
        same_length.push(if last == '0' { '1' } else { '0' });
        assert_eq!(same_length.len(), 64);
        assert!(require_first_parent(&same_length).is_err());
        assert!(require_first_parent(&zero[..63]).is_err());
        assert!(require_first_parent(&"zz".repeat(32)).is_err());
        assert_ne!(FIRST, CONTINUE);
    }

    #[test]
    fn continuation_uses_the_accepted_child_and_does_not_mix_or_dispatch() {
        let admitted = admit(&request()).unwrap();
        assert!(!admitted.apply && !admitted.gpu_dispatched && !admitted.moments_mixed);
        assert!(admitted.new_local_step);
        assert_eq!(admitted.version, CONTINUE);
        let mut carried = request();
        carried.carry_moments = true;
        let continued = admit(&carried).unwrap();
        assert!(!continued.new_local_step);
        assert_eq!(continued.participant, carried.participant);
        let mut foreign = request();
        foreign.moments_owner = "11".repeat(32);
        assert!(admit(&foreign).is_err());
        let mut length_only = request();
        length_only.parent = "ff".repeat(32);
        assert_eq!(length_only.parent.len(), 64);
        assert!(admit(&length_only).is_err());
        let mut zero = request();
        zero.parent = zero_digest().to_owned();
        zero.sealed_child = zero.parent.clone();
        assert!(admit(&zero).is_err());
        let mut stale = request();
        stale.fresh = false;
        assert!(admit(&stale).is_err());
        stale = request();
        stale.generation = stale.previous_generation;
        assert!(admit(&stale).is_err());
        stale = request();
        stale.expires = stale.issued;
        assert!(admit(&stale).is_err());
        let mut series = request();
        series.steps = 16;
        assert!(admit(&series).is_err());
    }
}
