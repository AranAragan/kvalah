use serde::Deserialize;

/// Economic routing after tool eligibility, permission, current health and queue checks.
/// A cloud disposition is advice to the caller. It never transmits the task.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Budget {
    prefer_local: bool,
    input_tokens: u64,
    min_tokens: u64,
    saved_tokens: i64,
    priced: bool,
    saved_usd: f64,
    min_usd: f64,
    success: Option<f64>,
    verified: Option<f64>,
    expected_tokens: i64,
    after_overhead: i64,
    eta_ms: f64,
    max_route_ms: f64,
    focused: bool,
}

impl Budget {
    pub fn decision(&self) -> &'static str {
        if self.prefer_local {
            return "local";
        }
        if self.input_tokens < self.min_tokens {
            return "small";
        }
        if self.saved_tokens <= 0 {
            return "tokens";
        }
        if self.priced && self.saved_usd <= self.min_usd {
            return "price";
        }
        if self.success.is_some_and(|s| s < 0.5) {
            return "quality";
        }
        if self.verified.is_some_and(|r| r < 0.3) {
            return "verification";
        }
        if self.expected_tokens <= 0 {
            return "expected";
        }
        if self.after_overhead <= 0 {
            return "overhead";
        }
        if self.eta_ms > self.max_route_ms && !self.focused {
            return "time";
        }
        "local"
    }
}
