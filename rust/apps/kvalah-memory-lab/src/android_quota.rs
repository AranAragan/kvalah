//! Android daily traffic account. The application supplies its local date
//! and retains ownership of the atomic profile journal.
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
    let request: Request = serde_json::from_value(crate::pilot_score::parse_unique_json(&raw)?)?;
    let ledger = request
        .ledger_json
        .as_ref()
        .map(|text| {
            if text.len() > 1024 {
                return Err(Failure::TrafficBudget);
            }
            crate::pilot_score::parse_unique_json(text.as_bytes())
                .map_err(|_| Failure::TrafficBudget)
        })
        .transpose()
        .and_then(Account::from_snapshot);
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
}
