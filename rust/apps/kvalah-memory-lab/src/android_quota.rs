//! Android daily traffic account. The application supplies its local date
//! and retains ownership of the atomic profile journal.
use crate::{android_wire, hash, hex, pilot_score::parse_unique_json};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, Read, Write};

const DAILY_BYTES: i64 = 1_024_000_000;
const SESSION_BYTES: i64 = (1 << 20) + 65_536 * (2 * 3_072 + 512);
const QA_BYTES: i64 = 262_144;
const SESSION_MS: i64 = 900_000;
const REQUEST_LIMIT: u64 = 4096;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Account {
    day: i64,
    used: i64,
    held: i64,
    deadline: i64,
    qa_used: i64,
    qa_held: bool,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Failure {
    TrafficBudget,
    TrafficQuota,
}

type Result<T> = std::result::Result<T, Failure>;

impl Account {
    fn from_raw_snapshot(snapshot: Option<&str>) -> Result<Self> {
        let raw = snapshot
            .map(|text| {
                if text.len() > 1024 {
                    return Err(Failure::TrafficBudget);
                }
                parse_unique_json(text.as_bytes()).map_err(|_| Failure::TrafficBudget)
            })
            .transpose()?;
        Self::from_snapshot(raw)
    }

    fn from_snapshot(snapshot: Option<Value>) -> Result<Self> {
        let Some(mut raw) = snapshot else {
            return Ok(Self::default());
        };
        let fields = raw.as_object_mut().ok_or(Failure::TrafficBudget)?;
        if !fields.contains_key("qa_used") && !fields.contains_key("qa_held") {
            fields.insert("qa_used".into(), Value::from(0));
            fields.insert("qa_held".into(), Value::from(false));
        }
        let account: Self = serde_json::from_value(raw).map_err(|_| Failure::TrafficBudget)?;
        account.validate()?;
        Ok(account)
    }

    fn validate(&self) -> Result<()> {
        if self.day <= 0
            || !(0..=DAILY_BYTES).contains(&self.used)
            || !(0..=self.used).contains(&self.held)
            || !(0..=QA_BYTES.min(self.used)).contains(&self.qa_used)
            || (self.held == 0 && (self.deadline != 0 || self.qa_held))
            || (self.held > 0 && self.deadline <= 0)
            || (self.qa_held && self.held > self.qa_used)
        {
            return Err(Failure::TrafficBudget);
        }
        Ok(())
    }

    fn roll(&mut self, today: i64) -> Result<()> {
        if today <= 0 || today < self.day {
            return Err(Failure::TrafficBudget);
        }
        if today > self.day {
            self.day = today;
            self.used = self.held;
            self.qa_used = if self.qa_held { self.held } else { 0 };
        }
        Ok(())
    }

    fn available(&mut self, today: i64, now_ms: i64, qa: bool) -> Result<i64> {
        if now_ms <= 0 || (self.held > 0 && now_ms < self.deadline) {
            return Err(Failure::TrafficBudget);
        }
        self.roll(today)?;
        let mut available = SESSION_BYTES.min(DAILY_BYTES - self.used);
        if qa {
            available = available.min(QA_BYTES - self.qa_used);
        }
        if available <= 0 {
            return Err(Failure::TrafficQuota);
        }
        Ok(available)
    }

    fn reserve(&mut self, today: i64, now_ms: i64, qa: bool, exact: i64) -> Result<i64> {
        let available = self.available(today, now_ms, qa)?;
        if !(0..=available).contains(&exact) {
            return Err(Failure::TrafficQuota);
        }
        self.held = if exact == 0 { available } else { exact };
        self.qa_held = qa;
        self.deadline = now_ms
            .checked_add(SESSION_MS)
            .ok_or(Failure::TrafficBudget)?;
        self.used += self.held;
        if qa {
            self.qa_used += self.held;
        }
        self.validate()?;
        Ok(self.held)
    }

    fn finish(&mut self, today: i64, reservation: i64, measured: i64, qa: bool) -> Result<()> {
        if self.held == 0
            || self.held != reservation
            || self.qa_held != qa
            || !(-1..=self.held).contains(&measured)
        {
            return Err(Failure::TrafficBudget);
        }
        self.roll(today)?;
        if measured >= 0 {
            let returned = self.held - measured;
            self.used -= returned;
            if qa {
                self.qa_used -= returned;
            }
        }
        self.held = 0;
        self.deadline = 0;
        self.qa_held = false;
        self.validate()
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Available {
        now_ms: i64,
    },
    Reserve {
        now_ms: i64,
        qa: bool,
        exact: i64,
    },
    Finish {
        reservation: i64,
        measured: i64,
        qa: bool,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    ledger_json: Option<String>,
    day: i64,
    operation: Operation,
}

#[derive(Debug, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
enum Response {
    Available {
        bytes: i64,
        daily_remaining: i64,
        qa_remaining: i64,
    },
    Reserved {
        bytes: i64,
        ledger: Account,
    },
    Finished {
        ledger: Account,
    },
    Denied {
        error: Failure,
    },
}

#[derive(Debug, Serialize)]
struct Reply {
    qa_limit: i64,
    before: Option<Account>,
    #[serde(flatten)]
    response: Response,
}

fn evaluate(mut ledger: Account, request: Request) -> Result<Response> {
    match request.operation {
        Operation::Available { now_ms } => Ok(Response::Available {
            bytes: ledger.available(request.day, now_ms, false)?,
            daily_remaining: DAILY_BYTES - ledger.used,
            qa_remaining: QA_BYTES - ledger.qa_used,
        }),
        Operation::Reserve { now_ms, qa, exact } => {
            let bytes = ledger.reserve(request.day, now_ms, qa, exact)?;
            Ok(Response::Reserved { bytes, ledger })
        }
        Operation::Finish {
            reservation,
            measured,
            qa,
        } => {
            ledger.finish(request.day, reservation, measured, qa)?;
            Ok(Response::Finished { ledger })
        }
    }
}

pub(super) fn command() -> io::Result<()> {
    let mut raw = Vec::new();
    io::stdin()
        .lock()
        .take(REQUEST_LIMIT + 1)
        .read_to_end(&mut raw)?;
    if raw.len() as u64 > REQUEST_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Android quota request exceeds its bound",
        ));
    }
    let request: Request = serde_json::from_value(parse_unique_json(&raw)?)?;
    let ledger = Account::from_raw_snapshot(request.ledger_json.as_deref());
    let before = ledger.as_ref().ok().copied();
    let response = ledger
        .and_then(|state| evaluate(state, request))
        .unwrap_or_else(|error| Response::Denied { error });
    let report = Reply {
        qa_limit: QA_BYTES,
        before,
        response,
    };
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &report)?;
    output.write_all(b"\n")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaAnchors {
    pub outcome_sha256: String,
    pub qa: bool,
    pub wire: Option<android_wire::Expected>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Persisted {
    day: i64,
    started_ms: u64,
    durable_ms: u64,
    before: Option<String>,
    after: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Primary {
    schema: u8,
    qa: bool,
    requested_bytes: i64,
    reserve_wall_ms: i64,
    reserve: Persisted,
    settlement: Persisted,
}

#[derive(Serialize)]
pub struct QuotaReview {
    outcome_sha256: String,
    qa_limit_bytes: i64,
    reservation_day: i64,
    settlement_day: i64,
    reserved_bytes: i64,
    recorded_wire_bytes: Option<i64>,
    charged_bytes: i64,
    returned_bytes: i64,
    daily_remaining_bytes: i64,
    qa_remaining_bytes: i64,
    pub transport: Option<android_wire::WireOutcome>,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn decode_snapshot(raw: Option<&str>) -> io::Result<Account> {
    Account::from_raw_snapshot(raw).map_err(|_| invalid("invalid primary Android quota snapshot"))
}

/// Replays the original AtomicFile bytes under the exact transaction rules.
/// A transport claim is present only with independent anchors and a verified wire receipt.
pub fn verify_quota(outcome: &[u8], expected: &QuotaAnchors) -> io::Result<QuotaReview> {
    let digest = hex(&hash(outcome));
    if outcome.len() > 8192 || digest != expected.outcome_sha256 {
        return Err(invalid("Android outcome differs from the external digest"));
    }
    let outcome = parse_unique_json(outcome)?;
    let event = outcome["event"].as_str();
    if !matches!(event, Some("terminal" | "stopped"))
        || (event == Some("terminal") && outcome["exit"].as_i64() != Some(0))
    {
        return Err(invalid("Android quota has no terminal settlement"));
    }
    let primary: Primary = serde_json::from_value(outcome["quota_primary"].clone())
        .map_err(|_| invalid("Android quota requires both primary journal transitions"))?;
    let (reserve, settlement) = (&primary.reserve, &primary.settlement);
    let ordered = outcome["started_ms"]
        .as_u64()
        .zip(outcome["elapsed_realtime_ms"].as_u64());
    if primary.schema != 1
        || primary.qa != expected.qa
        || !ordered.is_some_and(|(started, terminal)| {
            started <= reserve.started_ms
                && reserve.started_ms <= reserve.durable_ms
                && reserve.durable_ms <= settlement.started_ms
                && settlement.started_ms <= settlement.durable_ms
                && settlement.durable_ms <= terminal
        })
        || settlement.before.as_deref() != Some(reserve.after.as_str())
    {
        return Err(invalid(
            "Android quota mode, chronology or journal continuity differs",
        ));
    }

    let mut state = decode_snapshot(reserve.before.as_deref())?;
    let amount = state
        .reserve(
            reserve.day,
            primary.reserve_wall_ms,
            primary.qa,
            primary.requested_bytes,
        )
        .map_err(|_| invalid("Android reservation fails the original quota calculation"))?;
    if state != decode_snapshot(Some(&reserve.after))?
        || outcome["wire_reserved"].as_i64() != Some(amount)
    {
        return Err(invalid("Android persisted reservation differs"));
    }
    let measured = match outcome.get("wire_measured") {
        Some(Value::Null) if event == Some("stopped") => None,
        Some(raw) => Some(
            raw.as_i64()
                .filter(|n| *n >= 0)
                .ok_or_else(|| invalid("invalid Android wire measurement"))?,
        ),
        None => return Err(invalid("Android wire measurement is missing")),
    };
    state
        .finish(settlement.day, amount, measured.unwrap_or(-1), primary.qa)
        .map_err(|_| invalid("Android settlement fails the original quota calculation"))?;
    if state != decode_snapshot(Some(&settlement.after))? {
        return Err(invalid("Android persisted settlement differs"));
    }
    let transport = expected
        .wire
        .as_ref()
        .map(|anchors| android_wire::verify(&outcome, anchors))
        .transpose()
        .map_err(|_| invalid("Android signed wire receipt differs from the quota outcome"))?;
    if transport.as_ref().is_some_and(|wire| {
        i64::try_from(wire.row.started_at_ms).map_or(true, |at| at < primary.reserve_wall_ms)
    }) {
        return Err(invalid(
            "Android wire receipt predates its quota reservation",
        ));
    }
    let charged = measured.unwrap_or(amount);
    Ok(QuotaReview {
        outcome_sha256: digest,
        qa_limit_bytes: QA_BYTES,
        reservation_day: reserve.day,
        settlement_day: settlement.day,
        reserved_bytes: amount,
        recorded_wire_bytes: measured,
        charged_bytes: charged,
        returned_bytes: amount - charged,
        daily_remaining_bytes: DAILY_BYTES - state.used,
        qa_remaining_bytes: QA_BYTES - state.qa_used,
        transport,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quota_retains_precharged_bounds_across_restart_and_reversals()
    -> std::result::Result<(), Failure> {
        let (day, now) = (20_808, 1_750_000_000_000);
        let mut ledger = Account::default();
        assert_eq!(ledger.reserve(day, now, true, 0)?, QA_BYTES);
        assert_eq!(ledger.used, QA_BYTES);
        let snapshot = serde_json::to_value(ledger).unwrap();
        let mut reopened = Account::from_snapshot(Some(snapshot))?;
        assert_eq!(
            reopened.reserve(day + 1, now + 1, false, 1),
            Err(Failure::TrafficBudget)
        );
        assert_eq!(
            reopened.finish(day - 1, QA_BYTES, 0, true),
            Err(Failure::TrafficBudget)
        );
        assert_eq!(reopened, ledger);
        reopened.finish(day + 1, QA_BYTES, -1, true)?;
        assert_eq!(reopened.used, QA_BYTES);
        assert_eq!(reopened.qa_used, QA_BYTES);
        assert_eq!(
            reopened.finish(day + 1, QA_BYTES, 0, true),
            Err(Failure::TrafficBudget)
        );
        assert_eq!(
            reopened.reserve(day + 1, now + 1, true, 1),
            Err(Failure::TrafficQuota)
        );
        assert_eq!(
            reopened.reserve(day + 1, now + 1, false, 1_754_112)?,
            1_754_112
        );
        reopened.finish(day + 1, 1_754_112, 0, false)?;
        assert_eq!(reopened.used, QA_BYTES);
        Ok(())
    }

    #[test]
    fn quota_reads_the_original_journal_without_guessing_partial_qa_state() {
        let legacy = json!({"day":20_808,"used":30,"held":0,"deadline":0});
        let decoded = Account::from_snapshot(Some(legacy.clone())).unwrap();
        assert_eq!(
            (decoded.used, decoded.qa_used, decoded.qa_held),
            (30, 0, false)
        );
        let mut rejected = legacy;
        rejected["qa_used"] = json!(0);
        assert_eq!(
            Account::from_snapshot(Some(rejected.clone())),
            Err(Failure::TrafficBudget)
        );
        rejected["qa_held"] = Value::Null;
        assert_eq!(
            Account::from_snapshot(Some(rejected)),
            Err(Failure::TrafficBudget)
        );
    }

    fn primary_outcome(measured: Option<i64>) -> io::Result<Value> {
        let first = 20_808;
        let finished = first + 1;
        let wall = 1_750_000_000_000_i64;
        let mut state = Account::default();
        assert_eq!(state.reserve(first, wall, true, 0), Ok(QA_BYTES));
        let held = serde_json::to_string(&state)?;
        assert_eq!(
            state.finish(finished, QA_BYTES, measured.unwrap_or(-1), true),
            Ok(())
        );
        let settled = serde_json::to_string(&state)?;
        Ok(json!({
            "event":"stopped", "exit":1, "started_ms":90, "elapsed_realtime_ms":500,
            "wire_reserved":QA_BYTES, "wire_measured":measured,
            "quota_primary":{
                "schema":1, "qa":true, "reserve_wall_ms":wall, "requested_bytes":0,
                "reserve":{"day":first,"started_ms":100,"durable_ms":120,"before":null,"after":held},
                "settlement":{"day":finished,"started_ms":400,"durable_ms":420,"before":held,"after":settled}
            }
        }))
    }

    fn pinned_outcome(value: &Value) -> io::Result<(Vec<u8>, QuotaAnchors)> {
        let bytes = serde_json::to_vec(value)?;
        let anchors = QuotaAnchors {
            outcome_sha256: hex(&hash(&bytes)),
            qa: true,
            wire: None,
        };
        Ok((bytes, anchors))
    }

    #[test]
    fn quota_replays_both_atomic_writes_and_keeps_transport_provenance_separate() -> io::Result<()>
    {
        for measured in [Some(0), Some(19), None] {
            let (original, mut anchors) = pinned_outcome(&primary_outcome(measured)?)?;
            let report = verify_quota(&original, &anchors)?;
            assert_eq!(report.charged_bytes, measured.unwrap_or(QA_BYTES));
            assert_eq!(report.returned_bytes, QA_BYTES - report.charged_bytes);
            assert_eq!(report.settlement_day, report.reservation_day + 1);
            assert_eq!(report.qa_remaining_bytes, QA_BYTES - report.charged_bytes);
            assert!(report.transport.is_none());
            anchors.wire = Some(android_wire::Expected {
                run: "1".repeat(16),
                pin: "a".repeat(64),
                subject: "b".repeat(64),
                reservation: QA_BYTES as u64,
                exporter_binding: None,
            });
            assert!(verify_quota(&original, &anchors).is_err());
        }
        Ok(())
    }

    #[test]
    fn quota_rejects_a_rehashed_state_change_a_gap_and_a_missing_settlement() -> io::Result<()> {
        let original = primary_outcome(Some(19))?;
        let (_, pin) = pinned_outcome(&original)?;
        let mut changed = original.clone();
        changed["wire_measured"] = json!(0);
        let (bytes, recomputed) = pinned_outcome(&changed)?;
        assert!(verify_quota(&bytes, &pin).is_err());
        assert!(verify_quota(&bytes, &recomputed).is_err());
        for (field, replacement) in [
            ("day", json!(1)),
            ("started_ms", json!(119)),
            ("before", json!("{}")),
            ("after", Value::Null),
        ] {
            let mut changed = original.clone();
            changed["quota_primary"]["settlement"][field] = replacement;
            let (bytes, pin) = pinned_outcome(&changed)?;
            assert!(verify_quota(&bytes, &pin).is_err(), "accepted {field}");
        }
        let mut partial = original;
        partial["quota_primary"]["settlement"] = Value::Null;
        let (bytes, pin) = pinned_outcome(&partial)?;
        assert!(verify_quota(&bytes, &pin).is_err());
        Ok(())
    }

    #[test]
    fn quota_binds_a_signed_wire_receipt_to_the_pinned_run_and_reservation() -> io::Result<()> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use ring::{
            rand::SystemRandom,
            signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair},
        };

        let rng = SystemRandom::new();
        let scheme = &ECDSA_P256_SHA256_ASN1_SIGNING;
        let key = EcdsaKeyPair::generate_pkcs8(scheme, &rng)
            .map_err(|_| invalid("test key generation failed"))?;
        let signer = EcdsaKeyPair::from_pkcs8(scheme, key.as_ref(), &rng)
            .map_err(|_| invalid("test signing key rejected"))?;
        let leaf = crate::identity::certificate(&signer)?;
        let run = "1".repeat(16);
        let subject = "b".repeat(64);
        let binding = "c".repeat(64);
        let mut outcome = primary_outcome(Some(19))?;
        outcome["run"] = json!(run);
        let started = outcome["quota_primary"]["reserve_wall_ms"]
            .as_u64()
            .unwrap();
        let mut trace = json!({
            "schema":1,"run":run,"subject":subject,"pid":315,
            "started_at_ms":started + 1,"finished_elapsed_ms":73,
            "stages":[["tls_identity",1],["tls_server_config",2],["bind",3],["listening",4],
                      ["tcp_connected",7],["tls_authenticated",10],["exporter_bound",12]],
            "rejected_sources":0,"reservation":QA_BYTES,"tls_rx":11,"tls_tx":8,
            "exporter_binding":binding,
            "ok":false,"error":{"kind":"TimedOut","os_error":null}
        });
        let seal = |trace: &Value| -> io::Result<Value> {
            let body = serde_json::to_vec(trace)?;
            let message = [crate::campaign_readiness::ANDROID_WIRE_TRACE, &body].concat();
            let signature = signer
                .sign(&rng, &message)
                .map_err(|_| invalid("test signature failed"))?;
            Ok(
                json!({"leaf":STANDARD.encode(&leaf),"payload":STANDARD.encode(&body),
                "signature":STANDARD.encode(signature.as_ref())}),
            )
        };
        outcome["native_wire_receipt"] = seal(&trace)?;
        let (raw, mut pin) = pinned_outcome(&outcome)?;
        pin.wire = Some(android_wire::Expected {
            run,
            pin: hex(&hash(&leaf)),
            subject,
            reservation: QA_BYTES as u64,
            exporter_binding: Some(binding.clone()),
        });
        assert!(verify_quota(&raw, &pin)?.transport.unwrap().authenticated);
        pin.wire.as_mut().unwrap().exporter_binding = Some("d".repeat(64));
        assert!(verify_quota(&raw, &pin).is_err());
        pin.wire.as_mut().unwrap().exporter_binding = Some(binding);
        trace["started_at_ms"] = json!(started - 1);
        outcome["native_wire_receipt"] = seal(&trace)?;
        let (changed, _) = pinned_outcome(&outcome)?;
        pin.outcome_sha256 = hex(&hash(&changed));
        assert_eq!(
            verify_quota(&changed, &pin).err().unwrap().to_string(),
            "Android wire receipt predates its quota reservation"
        );
        Ok(())
    }
}
