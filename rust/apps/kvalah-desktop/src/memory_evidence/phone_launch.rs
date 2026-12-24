//! Separate submission from a timely, scoped listener observation.
use kvalah_memory_lab::campaign_readiness::MAX_OBSERVATION_AGE_MS;
#[cfg(any(windows, test))]
use kvalah_memory_lab::campaign_readiness::MobileStart;
use kvalah_protocol::hash::sha256;
use serde::Deserialize;
use std::io;

pub(crate) const ISSUED: &str = "CAMPAIGN-PHONE-START-ISSUED.json";
pub(crate) const LISTENER: &str = "CAMPAIGN-PHONE-LISTENER.json";
pub(crate) const RECORD_LIMIT: u64 = 8192;

#[cfg(any(windows, test))]
pub(crate) struct Sources {
    pub(crate) issued: Vec<u8>,
    pub(crate) listener: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issued {
    schema: u8,
    event: String,
    generation: String,
    phone_generation: String,
    scope: String,
    route: String,
    run: String,
    approval_sha256: String,
    readiness_sha256: String,
    proof_sha256: String,
    evaluated_at_ms: u64,
    fresh_until_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Listener {
    schema: u8,
    event: String,
    generation: String,
    phone_generation: String,
    scope: String,
    route: String,
    run: String,
    listener_confirmed: bool,
    proof_sha256: String,
    issued_record_sha256: String,
    listener_observed_ms: u64,
    #[serde(rename = "ready_check_ms")]
    _ready_check_ms: u64,
    submit_ms: u64,
    submit_to_listener_ms: u64,
    fresh_until_ms: u64,
}

pub(crate) struct Confirmed {
    #[cfg(any(windows, test))]
    issued: Issued,
    listener_observed_ms: u64,
}

fn digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_generation(text: &str) -> bool {
    text.parse::<u64>()
        .is_ok_and(|value| value > 0 && value.to_string() == text)
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

pub(crate) fn verify(
    issued_raw: &[u8],
    listener_raw: &[u8],
    generation: &str,
    route: &str,
) -> io::Result<Confirmed> {
    let issued: Issued = serde_json::from_slice(issued_raw)?;
    let listener: Listener = serde_json::from_slice(listener_raw)?;
    if issued.schema != 1
        || issued.event != "campaign_phone_start_issued"
        || !valid_generation(generation)
        || issued.generation != generation
        || !valid_generation(&issued.phone_generation)
        || issued.route != route
        || issued.run.is_empty()
        || ![
            &issued.scope,
            &issued.route,
            &issued.approval_sha256,
            &issued.readiness_sha256,
            &issued.proof_sha256,
        ]
        .into_iter()
        .all(|value| digest(value))
        || issued.evaluated_at_ms == 0
        || issued
            .fresh_until_ms
            .checked_sub(issued.evaluated_at_ms)
            .is_none_or(|window| window > MAX_OBSERVATION_AGE_MS)
    {
        return Err(invalid(
            "S21 issuance record belongs to another campaign or window",
        ));
    }
    if listener.schema != 1
        || listener.event != "campaign_phone_listener_observed"
        || !listener.listener_confirmed
        || listener.generation != issued.generation
        || listener.phone_generation != issued.phone_generation
        || listener.scope != issued.scope
        || listener.route != issued.route
        || listener.run != issued.run
        || listener.proof_sha256 != issued.proof_sha256
        || listener.issued_record_sha256 != sha256(issued_raw).to_string()
        || listener.fresh_until_ms != issued.fresh_until_ms
        || !(issued.evaluated_at_ms..=issued.fresh_until_ms)
            .contains(&listener.listener_observed_ms)
        || listener.submit_ms > listener.submit_to_listener_ms
    {
        return Err(invalid(
            "S21 listener observation does not confirm this issuance",
        ));
    }
    Ok(Confirmed {
        #[cfg(any(windows, test))]
        issued,
        listener_observed_ms: listener.listener_observed_ms,
    })
}

impl Confirmed {
    pub(crate) fn observed_ms(&self) -> u64 {
        self.listener_observed_ms
    }

    #[cfg(any(windows, test))]
    pub(crate) fn require_current(
        &self,
        proof: &MobileStart,
        run: &str,
        approval: &str,
        readiness: &[u8],
        now_ms: u64,
    ) -> io::Result<()> {
        if self.issued.phone_generation != proof.generation
            || self.issued.scope != proof.scope
            || self.issued.run != run
            || self.issued.approval_sha256 != approval
            || self.issued.readiness_sha256 != sha256(readiness).to_string()
            || self.issued.fresh_until_ms != proof.fresh_until_ms
            || self.issued.evaluated_at_ms > proof.issued_ms
            || self.listener_observed_ms > now_ms
            || now_ms > proof.fresh_until_ms
        {
            return Err(invalid(
                "S21 listener does not bind the current campaign readiness",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn test_records(route: &str) -> io::Result<Sources> {
    use serde_json::json;
    let issued = serde_json::to_vec(&json!({
        "schema":1, "event":"campaign_phone_start_issued", "generation":"1",
        "phone_generation":"2", "scope":"a".repeat(64), "route":route, "run":"fixture-s21",
        "approval_sha256":"b".repeat(64), "readiness_sha256":sha256(b"readiness").to_string(),
        "proof_sha256":"c".repeat(64), "evaluated_at_ms":100, "fresh_until_ms":4900,
    }))?;
    let listener = serde_json::to_vec(&json!({
        "schema":1, "event":"campaign_phone_listener_observed", "generation":"1",
        "phone_generation":"2", "scope":"a".repeat(64), "route":route, "run":"fixture-s21",
        "listener_confirmed":true, "proof_sha256":"c".repeat(64),
        "issued_record_sha256":sha256(&issued).to_string(), "listener_observed_ms":200,
        "ready_check_ms":60, "submit_ms":30, "submit_to_listener_ms":90, "fresh_until_ms":4900,
    }))?;
    Ok(Sources { issued, listener })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepting_a_listener_requires_matching_issuance_and_current_readiness() -> io::Result<()> {
        let route = "d".repeat(64);
        let sources = test_records(&route)?;
        let verified = verify(&sources.issued, &sources.listener, "1", &route)?;
        assert_eq!(verified.observed_ms(), 200);
        let proof = MobileStart {
            scope: "a".repeat(64),
            generation: "2".into(),
            read_grant: "e".repeat(64),
            expires_ms: 10_000,
            issued_ms: 201,
            fresh_until_ms: 4900,
        };
        let approval = "b".repeat(64);
        verified.require_current(&proof, "fixture-s21", &approval, b"readiness", 250)?;
        for now in [199, 4901] {
            assert!(
                verified
                    .require_current(&proof, "fixture-s21", &approval, b"readiness", now)
                    .is_err()
            );
        }
        for (run, pin, readiness) in [
            ("other", approval.as_str(), b"readiness".as_slice()),
            ("fixture-s21", route.as_str(), b"readiness".as_slice()),
            ("fixture-s21", approval.as_str(), b"other".as_slice()),
        ] {
            assert!(
                verified
                    .require_current(&proof, run, pin, readiness, 250)
                    .is_err()
            );
        }
        assert!(verify(&sources.issued, b"", "1", &route).is_err());
        assert!(verify(&sources.issued, &sources.listener, "2", &route).is_err());
        assert!(verify(&sources.issued, &sources.listener, "1", &approval).is_err());
        for (field, value) in [
            ("phone_generation", json!("3")),
            ("scope", json!(route)),
            ("listener_confirmed", json!(false)),
            ("proof_sha256", json!(approval)),
            ("issued_record_sha256", json!(approval)),
            ("listener_observed_ms", json!(4901)),
            ("submit_to_listener_ms", json!(29)),
        ] {
            let mut listener: serde_json::Value = serde_json::from_slice(&sources.listener)?;
            listener[field] = value;
            assert!(
                verify(
                    &sources.issued,
                    &serde_json::to_vec(&listener)?,
                    "1",
                    &route
                )
                .is_err(),
                "{field}"
            );
        }
        Ok(())
    }
}
