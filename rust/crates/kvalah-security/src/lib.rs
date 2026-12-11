#![forbid(unsafe_code)]
//! Control-plane authentication. Trusted device/session/key values must come from
//! registration or trusted local state, never from the envelope being verified.
mod envelope;
mod kc2;
mod keys;
mod replay;

pub use envelope::{
    EnvelopeKind, EvaluationScope, StorageScope, VerifiedEnvelope, verify_envelope,
};
pub use kc2::{
    AuthenticatedRequest, Kc2Headers, Kc2Message, Kc2Request, RegisteredDevice, parse_kc2_message,
};
pub use keys::WorkerSigningKey as SyntheticSecretStore;
pub use keys::{PublicIdentity, SecretStore, WorkerRecord, WorkerSigningKey};
pub use replay::{IsolatedReplayStore, ReplayStore};

use kvalah_core::{ErrorCode, KvalahError};

fn err(code: ErrorCode) -> KvalahError {
    KvalahError::new(code, code.name())
}
