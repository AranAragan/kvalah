#![forbid(unsafe_code)]

mod error;
mod replay;
pub use error::{ErrorCategory, ErrorCode, KvalahError, Result};
pub use replay::{ReplayClock, ReplayIds};

use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

pub const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

macro_rules! opaque_id {
    ($($kind:ident),+ $(,)?) => {$(
        #[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $kind(String);

        impl $kind {
            pub fn as_str(&self) -> &str { &self.0 }
        }
        impl TryFrom<String> for $kind {
            type Error = KvalahError;
            fn try_from(value: String) -> Result<Self> {
                if value.is_empty() || value.len() > 128 ||
                    !value.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b)) {
                    return Err(KvalahError::new(ErrorCode::InvalidSchema, concat!("invalid ", stringify!($kind))));
                }
                Ok(Self(value))
            }
        }
        impl From<$kind> for String {
            fn from(value: $kind) -> Self { value.0 }
        }
        impl FromStr for $kind {
            type Err = KvalahError;
            fn from_str(value: &str) -> Result<Self> { value.to_owned().try_into() }
        }
        impl fmt::Display for $kind {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.0) }
        }
    )+};
}

opaque_id!(
    DeviceId,
    SessionId,
    AssignmentId,
    RoundId,
    ExperimentId,
    ExpertId
);

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl FromStr for Sha256Digest {
    type Err = KvalahError;
    fn from_str(value: &str) -> Result<Self> {
        let error = || {
            KvalahError::new(
                ErrorCode::InvalidSchema,
                "expected 64 lower-case hex characters",
            )
        };
        if value.len() != 64 {
            return Err(error());
        }
        fn nibble(ch: u8) -> Option<u8> {
            match ch {
                b'0'..=b'9' => Some(ch - b'0'),
                b'a'..=b'f' => Some(ch - b'a' + 10),
                _ => None,
            }
        }
        let mut bytes = [0; 32];
        for (out, pair) in bytes.iter_mut().zip(value.as_bytes().as_chunks::<2>().0) {
            *out = nibble(pair[0]).ok_or_else(error)? * 16 + nibble(pair[1]).ok_or_else(error)?;
        }
        Ok(Self(bytes))
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Serialize for Sha256Digest {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Sha256Digest {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

macro_rules! digest_type {
    ($($kind:ident),+ $(,)?) => {$(
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $kind(pub Sha256Digest);
    )+};
}

digest_type!(CheckpointHash, ArtifactHash, RuntimeFingerprint);

macro_rules! safe_integer {
    ($($kind:ident),+ $(,)?) => {$(
        #[derive(Debug, Clone, Copy, Default, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
        #[serde(try_from = "u64", into = "u64")]
        pub struct $kind(u64);

        impl $kind {
            pub const fn get(self) -> u64 { self.0 }
            pub fn checked_add(self, value: Self) -> Result<Self> {
                // Both operands are bounded by MAX_SAFE_INTEGER, so this addition fits u64.
                (self.0 + value.0).try_into()
            }
            pub fn checked_mul(self, factor: u64) -> Result<Self> {
                self.0.checked_mul(factor).filter(|n| *n <= MAX_SAFE_INTEGER)
                    .map(Self).ok_or_else(|| KvalahError::new(ErrorCode::InvalidSchema, "integer overflow"))
            }
        }
        impl TryFrom<u64> for $kind {
            type Error = KvalahError;
            fn try_from(value: u64) -> Result<Self> {
                if value > MAX_SAFE_INTEGER {
                    return Err(KvalahError::new(ErrorCode::InvalidSchema, "integer exceeds the exact JavaScript range"));
                }
                Ok(Self(value))
            }
        }
        impl From<$kind> for u64 {
            fn from(value: $kind) -> Self { value.0 }
        }
    )+};
}

safe_integer!(TokenCount, ByteCount, SafeIndex, Timestamp, LeaseDuration);

impl Timestamp {
    pub fn add_lease(self, duration_ms: LeaseDuration) -> Result<Self> {
        (self.0 + duration_ms.get()).try_into()
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub struct MonotonicMillis(pub u64);

impl MonotonicMillis {
    pub fn elapsed_since(self, start: Self) -> Result<LeaseDuration> {
        self.0
            .checked_sub(start.0)
            .ok_or_else(|| {
                KvalahError::new(ErrorCode::InvalidSchema, "monotonic time moved backwards")
            })?
            .try_into()
    }
}

pub trait Clock {
    fn utc_millis(&self) -> Timestamp;
    fn monotonic_millis(&self) -> MonotonicMillis;
}

pub trait IdSource {
    fn next_assignment(&mut self) -> Result<AssignmentId>;
    fn next_round(&mut self) -> Result<RoundId>;
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub struct TrainCursor {
    pub epoch: SafeIndex,
    pub index: SafeIndex,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

impl TryFrom<String> for ProtocolVersion {
    type Error = KvalahError;
    fn try_from(value: String) -> Result<Self> {
        let error = || {
            KvalahError::new(
                ErrorCode::UnsupportedProtocol,
                "invalid HTTP protocol version",
            )
        };
        let (major, minor) = value.split_once('.').ok_or_else(error)?;
        let parse = |part: &str| {
            part.parse::<u16>()
                .ok()
                .filter(|n| n.to_string() == part)
                .ok_or_else(error)
        };
        Ok(Self {
            major: parse(major)?,
            minor: parse(minor)?,
        })
    }
}

impl From<ProtocolVersion> for String {
    fn from(value: ProtocolVersion) -> Self {
        format!("{}.{}", value.major, value.minor)
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct BuildIdentity {
    pub app_version: String,
    pub app_build: String,
    pub source_commit: String,
    pub git_tree: String,
    pub python_sidecar: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn token_numbers_respect_binary64_range(n in any::<u64>(), add in 0..=MAX_SAFE_INTEGER) {
            prop_assert_eq!(TokenCount::try_from(n).is_ok(), n <= MAX_SAFE_INTEGER);
            if let Ok(token) = TokenCount::try_from(n) {
                let sum = token.checked_add(TokenCount::try_from(add).unwrap());
                prop_assert_eq!(sum.is_ok(), n + add <= MAX_SAFE_INTEGER);
            }
        }
    }

    #[test]
    fn lease_never_wraps_and_monotonic_is_separate() {
        let max = LeaseDuration::try_from(MAX_SAFE_INTEGER).unwrap();
        assert!(max.checked_mul(u64::MAX).is_err());
        assert!(Timestamp::try_from(1).unwrap().add_lease(max).is_err());
        assert!(
            MonotonicMillis(5)
                .elapsed_since(MonotonicMillis(6))
                .is_err()
        );
    }

    #[test]
    fn validates_ids_digests_and_versions() {
        assert!(
            "dev-0123456789abcdef0123456789abcdef"
                .parse::<DeviceId>()
                .is_ok()
        );
        assert!("round/123".parse::<RoundId>().is_err());
        assert!(serde_json::from_str::<TokenCount>("9007199254740992").is_err());
        assert!("a0".repeat(32).parse::<Sha256Digest>().is_ok());
        assert!("A0".repeat(32).parse::<Sha256Digest>().is_err());
        assert_eq!(
            serde_json::from_str::<ProtocolVersion>("\"2.0\"")
                .unwrap()
                .major,
            2
        );
        assert!(serde_json::from_str::<ProtocolVersion>("\"02.0\"").is_err());
    }
}
