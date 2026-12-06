use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    Domain,
    Transport,
    Security,
    Internal,
}

macro_rules! codes {
    ($($code:ident => $wire:literal, $status:literal, $cat:ident;)+) => {
        #[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
        pub enum ErrorCode { $(#[serde(rename = $wire)] $code),+ }
        impl ErrorCode {
            pub const ALL: &'static [Self] = &[$(Self::$code),+];
            pub const fn name(self) -> &'static str { match self { $(Self::$code => $wire),+ } }
            pub const fn http_status(self) -> u16 { match self { $(Self::$code => $status),+ } }
            pub const fn category(self) -> ErrorCategory { match self { $(Self::$code => ErrorCategory::$cat),+ } }
        }
        impl FromStr for ErrorCode {
            type Err = KvalahError;
            fn from_str(value: &str) -> Result<Self> {
                match value {
                    $($wire => Ok(Self::$code),)+
                    _ => Err(KvalahError::new(Self::InvalidSchema, "unknown reason code")),
                }
            }
        }
    };
}

codes! {
    Unauthorized => "UNAUTHORIZED", 401, Security;
    BadSignature => "BAD_SIGNATURE", 401, Security;
    ClockSkew => "CLOCK_SKEW", 401, Security;
    Replay => "REPLAY", 401, Security;
    Revoked => "REVOKED", 403, Security;
    ForbiddenScope => "FORBIDDEN_SCOPE", 403, Security;
    NotOwner => "NOT_OWNER", 403, Security;
    PendingApproval => "PENDING_APPROVAL", 403, Security;
    ConsentRequired => "CONSENT_REQUIRED", 403, Security;
    NotFound => "NOT_FOUND", 404, Domain;
    Stale => "STALE", 409, Domain;
    Conflict => "CONFLICT", 409, Domain;
    DuplicateDifferent => "DUPLICATE_DIFFERENT", 409, Security;
    SessionSuperseded => "SESSION_SUPERSEDED", 409, Security;
    SessionRequired => "SESSION_REQUIRED", 409, Security;
    InvalidTransition => "INVALID_TRANSITION", 409, Domain;
    Immutable => "IMMUTABLE", 409, Domain;
    Stopped => "STOPPED", 409, Domain;
    Paused => "PAUSED", 409, Domain;
    ChunkRetry => "CHUNK_RETRY", 409, Transport;
    LeaseExpired => "LEASE_EXPIRED", 410, Domain;
    StoragePartWindow => "STORAGE_PART_WINDOW", 409, Domain;
    PairingExpired => "PAIRING_EXPIRED", 410, Security;
    TooLarge => "TOO_LARGE", 413, Domain;
    InvalidSchema => "INVALID_SCHEMA", 422, Domain;
    InvalidTensor => "INVALID_TENSOR", 422, Domain;
    Nonfinite => "NONFINITE", 422, Domain;
    HashMismatch => "HASH_MISMATCH", 422, Security;
    TokenMismatch => "TOKEN_MISMATCH", 422, Domain;
    FrozenAChanged => "FROZEN_A_CHANGED", 422, Domain;
    UpdateNormLimit => "UPDATE_NORM_LIMIT", 422, Domain;
    MemoryTelemetry => "MEMORY_TELEMETRY", 422, Domain;
    InsufficientUnifiedMemory => "BLOCKED_INSUFFICIENT_UNIFIED_MEMORY", 409, Domain;
    RuntimeRequired => "RUNTIME_REQUIRED", 422, Domain;
    RuntimeMismatch => "RUNTIME_MISMATCH", 422, Security;
    ModelRequired => "MODEL_REQUIRED", 422, Domain;
    PreflightFailed => "PREFLIGHT_FAILED", 422, Domain;
    DownloadApproval => "DOWNLOAD_APPROVAL", 422, Security;
    SetupRequired => "SETUP_REQUIRED", 422, Domain;
    InviteReplace => "INVITE_REPLACE", 409, Domain;
    DiskSpace => "DISK_SPACE", 422, Domain;
    SmokeBlocked => "SMOKE_BLOCKED", 409, Domain;
    UnsupportedProtocol => "UNSUPPORTED_PROTOCOL", 422, Domain;
    DatasetRequired => "DATASET_REQUIRED", 422, Domain;
    DatasetInvalid => "DATASET_INVALID", 422, Domain;
    ModelUnverified => "MODEL_UNVERIFIED", 422, Security;
    NoTargetTokens => "NO_TARGET_TOKENS", 422, Domain;
    ConversionInvalid => "CONVERSION_INVALID", 422, Domain;
    ConversionSourceUnavailable => "CONVERSION_SOURCE_UNAVAILABLE", 503, Transport;
    DatasetSplitOverlap => "DATASET_SPLIT_OVERLAP", 422, Domain;
    CheckpointIncompatible => "CHECKPOINT_INCOMPATIBLE", 422, Domain;
    RateLimited => "RATE_LIMITED", 429, Transport;
    TooManyAttempts => "TOO_MANY_ATTEMPTS", 429, Security;
    TrafficCap => "TRAFFIC_CAP", 429, Domain;
    Unavailable => "UNAVAILABLE", 503, Transport;
    NoTask => "NO_TASK", 204, Domain;
    Internal => "INTERNAL", 500, Internal;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvalahError {
    pub code: ErrorCode,
    pub message: String,
}

impl KvalahError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for KvalahError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.name(), self.message)
    }
}

impl std::error::Error for KvalahError {}

pub type Result<T> = std::result::Result<T, KvalahError>;
