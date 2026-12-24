//! Decode the response from the existing USB management channel before using it.
use crate::{hash, hex, parse_id, pilot_score::parse_unique_json};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;

#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    Checking,
    Busy,
    Armed,
    QualificationArmed,
    UiQualificationArmed,
    LocalConsentRequired,
    Listening,
    // A pinned leaf alone does not verify the observation's signature or scope.
    SignedObservation {
        observation: Value,
        #[serde(skip)]
        original: Vec<u8>,
    },
    SavedOutcome {
        outcome: Value,
        #[serde(skip)]
        original: Vec<u8>,
    },
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn run_id(value: &str) -> bool {
    value.len() == 16
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn base64(value: &str, max_bytes: usize) -> io::Result<Vec<u8>> {
    let decoded = STANDARD.decode(value).map_err(io::Error::other)?;
    if decoded.is_empty() || decoded.len() > max_bytes || STANDARD.encode(&decoded) != value {
        return Err(invalid("USB response encoding or length differs"));
    }
    Ok(decoded)
}

fn broadcast_reply(raw: &str) -> io::Result<(&str, &str)> {
    if raw.len() > 16 * 1024 {
        return Err(invalid("Android controller response exceeds its bound"));
    }
    let mut replies = raw
        .trim()
        .lines()
        .filter_map(|line| line.strip_prefix("Broadcast completed: result="));
    replies
        .next()
        .filter(|_| replies.next().is_none())
        .and_then(|reply| reply.split_once(", data=\""))
        .and_then(|(result, data)| Some((result, data.strip_suffix('"')?)))
        .ok_or_else(|| invalid("Android controller has no unique response"))
}

pub fn verify_submission(raw: &str) -> io::Result<()> {
    if broadcast_reply(raw)? != ("0", "submitted") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Android controller did not queue the request",
        ));
    }
    Ok(())
}

pub fn status(raw: &str, pin: &str, run: Option<&str>) -> io::Result<Status> {
    if !parse_id(pin).is_ok_and(|bytes| hex(&bytes) == pin) || run.is_some_and(|id| !run_id(id)) {
        return Err(invalid("USB status has invalid independent bounds"));
    }
    let (result, data) = broadcast_reply(raw)?;
    if matches!(result, "0" | "2") && data == "checking" {
        return Ok(Status::Checking);
    }
    if result != "0" {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Android controller refused the status request",
        ));
    }
    let (kind, identity) = data
        .split_once('_')
        .ok_or_else(|| invalid("Android status is unrecognized"))?;
    if let Some(run) = run {
        if kind == "terminal" {
            let original = base64(identity, 8192)?;
            let outcome = parse_unique_json(&original)?;
            if outcome["run"] == run
                && matches!(outcome["event"].as_str(), Some("terminal" | "stopped"))
            {
                return Ok(Status::SavedOutcome { outcome, original });
            }
            return Err(invalid(
                "Android terminal belongs to another run or is incomplete",
            ));
        }
        if kind == "ready" {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Envelope {
                leaf: String,
                payload: String,
                signature: String,
            }
            let original = base64(identity, 8192)?;
            let observation = parse_unique_json(&original)?;
            let envelope: Envelope = serde_json::from_value(observation.clone())?;
            let leaf = base64(&envelope.leaf, 1024)?;
            base64(&envelope.payload, 4096)?;
            base64(&envelope.signature, 72)?;
            if hex(&hash(&leaf)) != pin {
                return Err(invalid(
                    "Android readiness leaf differs from the enrolled pin",
                ));
            }
            return Ok(Status::SignedObservation {
                observation,
                original,
            });
        }
    }
    if identity != pin {
        return Err(invalid("Android USB status differs from the enrolled pin"));
    }
    Ok(match kind {
        "busy" => Status::Busy,
        "armed" => Status::Armed,
        "qualarmed" => Status::QualificationArmed,
        "uiarmed" => Status::UiQualificationArmed,
        "consent" => Status::LocalConsentRequired,
        "listening" if run.is_some() => Status::Listening,
        _ => return Err(invalid("Android status is outside the requested run scope")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_submission_is_not_readiness_or_a_listener() -> io::Result<()> {
        let reply = "Broadcast completed: result=0, data=\"submitted\"\n";
        verify_submission(reply)?;
        assert!(verify_submission(&reply.repeat(2)).is_err());
        assert!(verify_submission("Broadcast completed: result=1, data=\"submitted\"").is_err());
        assert!(verify_submission("Broadcast completed: result=0, data=\"listening\"").is_err());
        assert!(status(reply, &"4".repeat(64), Some("0123456789abcdef")).is_err());
        Ok(())
    }

    #[test]
    fn usb_status_keeps_ui_consent_and_listening_distinct() -> io::Result<()> {
        let pin = "a1".repeat(32);
        let run = "0123456789abcdef";
        let reply = |data: &str| {
            format!("Broadcasting: Intent\nBroadcast completed: result=0, data=\"{data}\"\n")
        };
        assert!(matches!(
            status(&reply(&format!("qualarmed_{pin}")), &pin, None)?,
            Status::QualificationArmed
        ));
        assert!(matches!(
            status(&reply(&format!("uiarmed_{pin}")), &pin, None)?,
            Status::UiQualificationArmed
        ));
        let visible = reply(&format!("listening_{pin}"));
        assert!(matches!(
            status(&visible, &pin, Some(run))?,
            Status::Listening
        ));
        assert!(status(&visible, &pin, None).is_err());
        assert!(status(&visible, &"fe".repeat(32), Some(run)).is_err());
        assert!(status(&format!("{visible}{visible}"), &pin, Some(run)).is_err());
        for message in [
            br#"{"run":"0123456789abcdee","event":"terminal"}"#.as_slice(),
            br#"{"run":"0123456789abcdef","event":"started"}"#,
            br#"{"run":"0123456789abcdef","event":"stopped","run":"0123456789abcdef"}"#,
        ] {
            assert!(
                status(
                    &reply(&format!("terminal_{}", STANDARD.encode(message))),
                    &pin,
                    Some(run)
                )
                .is_err()
            );
        }
        let original = b"{\n \"run\":\"0123456789abcdef\", \"event\": \"stopped\"\n}";
        let saved = reply(&format!("terminal_{}", STANDARD.encode(original)));
        assert!(matches!(
            status(&saved, &pin, Some(run))?,
            Status::SavedOutcome { original: raw, .. } if raw == original
        ));
        assert!(status(&saved, &pin, None).is_err());
        Ok(())
    }

    #[test]
    fn readiness_status_preserves_the_original_signed_envelope() -> io::Result<()> {
        let leaf = b"test leaf";
        let pin = hex(&hash(leaf));
        let original = format!(
            "{{\n  \"signature\":\"{}\", \"payload\":\"{}\", \"leaf\":\"{}\"\n}}",
            STANDARD.encode(b"signature"),
            STANDARD.encode(b"payload"),
            STANDARD.encode(leaf),
        );
        let reply = format!(
            "Broadcast completed: result=0, data=\"ready_{}\"\n",
            STANDARD.encode(&original)
        );
        assert!(matches!(
            status(&reply, &pin, Some("0123456789abcdef"))?,
            Status::SignedObservation { original: raw, .. } if raw == original.as_bytes()
        ));
        assert!(status(&reply, &"0".repeat(64), Some("0123456789abcdef")).is_err());
        Ok(())
    }
}
