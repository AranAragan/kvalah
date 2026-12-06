use std::{fmt, time::Duration};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Diagnostic {
    DnsError,
    ConnectTimeout,
    TlsError,
    PinMismatch,
    ResponseTimeout,
    ConnectionReset,
    RateLimited,
    Unavailable,
    InvalidSignature,
    SessionRequired,
    SessionSuperseded,
    Cancelled,
    QueueFull,
    Limit,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Connect,
    Tls,
    Headers,
    Body,
    UploadConfirmation,
    ReadProgress,
}

/// `code` is the Node wire reason. The more specific `category` is local only.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransportError {
    pub category: Diagnostic,
    pub code: String,
    pub http_status: Option<u16>,
    pub correlation_id: Option<String>,
    pub retry_after: Option<Duration>,
    pub phase: Option<Phase>,
    pub channel: Option<crate::Channel>,
}

impl TransportError {
    pub fn new(category: Diagnostic, code: &str) -> Self {
        Self {
            category,
            code: code.into(),
            http_status: None,
            correlation_id: None,
            retry_after: None,
            phase: None,
            channel: None,
        }
    }
    pub(crate) fn local(category: Diagnostic) -> Self {
        use Diagnostic::*;
        Self::new(
            category,
            match category {
                PinMismatch => "UNAUTHORIZED",
                InvalidSignature => "BAD_SIGNATURE",
                SessionRequired => "SESSION_REQUIRED",
                SessionSuperseded => "SESSION_SUPERSEDED",
                RateLimited | QueueFull => "RATE_LIMITED",
                Limit => "TOO_LARGE",
                _ => "UNAVAILABLE",
            },
        )
    }
    pub(crate) fn schema() -> Self {
        Self::new(Diagnostic::Unknown, "INVALID_SCHEMA")
    }
    pub(crate) fn during(mut self, phase: Phase) -> Self {
        self.phase = Some(phase);
        self
    }
    pub fn terminal(&self) -> bool {
        matches!(
            self.code.as_str(),
            "REVOKED"
                | "SESSION_SUPERSEDED"
                | "UNAUTHORIZED"
                | "BAD_SIGNATURE"
                | "UNSUPPORTED_PROTOCOL"
        )
    }
}
impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({:?})", self.code, self.category)
    }
}
impl std::error::Error for TransportError {}

/// Preserve an explicit Coordinator reason even when it differs from the HTTP status.
/// Bound parsing independently of the caller (also used by the streaming client).
pub fn response_error(status: u16, body: &[u8]) -> Option<TransportError> {
    if status < 300 {
        return None;
    }
    let mut error = if status < 400 {
        TransportError::new(Diagnostic::Unknown, "FORBIDDEN_SCOPE")
    } else if body.len() > 64 * 1024 {
        TransportError::local(Diagnostic::Limit)
    } else {
        let parsed = serde_json::from_slice::<serde_json::Value>(body).ok();
        let value = parsed.as_ref().and_then(|v| v.get("error"));
        let code = value
            .and_then(|v| v.get("code")?.as_str())
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .and_then(|code| code.parse::<kvalah_core::ErrorCode>().ok())
            .map(kvalah_core::ErrorCode::name)
            .unwrap_or("INTERNAL");
        let category = match code {
            "RATE_LIMITED" => Diagnostic::RateLimited,
            "BAD_SIGNATURE" => Diagnostic::InvalidSignature,
            "SESSION_SUPERSEDED" => Diagnostic::SessionSuperseded,
            "SESSION_REQUIRED" => Diagnostic::SessionRequired,
            "UNAVAILABLE" => Diagnostic::Unavailable,
            _ if status == 429 => Diagnostic::RateLimited,
            _ if status == 503 => Diagnostic::Unavailable,
            _ => Diagnostic::Unknown,
        };
        let mut e = TransportError::new(category, code);
        e.correlation_id = value
            .and_then(|v| v.get("correlation_id")?.as_str())
            .filter(|s| s.len() <= 128)
            .map(String::from);
        e
    };
    error.http_status = Some(status);
    Some(error)
}
