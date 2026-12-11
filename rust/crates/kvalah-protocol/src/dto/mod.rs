mod compute;
mod local;

pub use compute::*;
pub use local::*;

use crate::canonical::{Limits, canonical_json};
use kvalah_core::{ErrorCode, KvalahError, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use std::collections::BTreeMap;

pub type Fields = BTreeMap<String, serde_json::Value>;

// An absent member, explicit null and a value have different signed JSON.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Field<T> {
    #[default]
    Absent,
    Null,
    Value(T),
}

impl<T> Field<T> {
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }
}

impl<T: Serialize> Serialize for Field<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Value(value) => value.serialize(serializer),
            Self::Null => serializer.serialize_none(),
            Self::Absent => Err(serde::ser::Error::custom("absent member must be skipped")),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Field<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Ok(match Option::<T>::deserialize(deserializer)? {
            Some(value) => Self::Value(value),
            None => Self::Null,
        })
    }
}

fn required_nullable<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::deserialize(deserializer)
}

// No authenticator uses this round-trip representation to verify a message.
// Verification hashes the original payload using the canonical byte codec.
pub fn decode<T: DeserializeOwned>(input: &[u8], limits: Limits) -> Result<T> {
    let canonical = canonical_json(input, limits)?;
    serde_json::from_slice(&canonical)
        .map_err(|error| KvalahError::new(ErrorCode::InvalidSchema, error.to_string()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedAssignment<T> {
    pub manifest: T,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedReceipt<T> {
    pub record: T,
    pub signature: String,
}
