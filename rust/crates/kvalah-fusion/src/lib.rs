pub mod aggregation;
pub mod composition;
pub mod dataset;
pub mod evaluation;
pub mod experts;
pub mod mesh;
pub mod registry;
pub mod research;
pub mod round;
pub mod training;
pub mod training_evidence;

use kvalah_core::{ErrorCode, KvalahError};

fn error(code: ErrorCode, message: &'static str) -> KvalahError {
    KvalahError::new(code, message)
}

fn canonical(value: &impl serde::Serialize, limit: usize) -> kvalah_core::Result<Vec<u8>> {
    use kvalah_protocol::canonical::{Limits, canonical_json};
    let serialized = serde_json::to_vec(value)
        .map_err(|_| error(ErrorCode::InvalidSchema, "cannot serialize Fusion contract"))?;
    canonical_json(
        &serialized,
        Limits {
            input_bytes: limit,
            output_bytes: limit,
            depth: 48,
            nodes: (limit / 2).max(1024),
        },
    )
}
