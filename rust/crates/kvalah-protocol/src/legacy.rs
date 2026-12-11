//! Common immutable schema of the legacy CPU/mock parity profile.
use crate::{canonical::Limits, hash::hash_json, tensors::TensorSpec};
use kvalah_core::{ErrorCode, KvalahError, Result, Sha256Digest};
use serde_json::{Map, json};

pub const TEST_PROFILE: &str = "tiny-test-ffa-r4";

pub fn test_tensor_specs(include_a: bool) -> Vec<TensorSpec> {
    let mut out = Vec::new();
    for layer in 0..2 {
        for (target, width) in [("q_proj", 64), ("v_proj", 32)] {
            let prefix = format!("layers.{layer}.self_attn.{target}");
            if include_a {
                out.push(TensorSpec {
                    name: format!("{prefix}.A"),
                    shape: vec![4, 64],
                    dtype: "F32".into(),
                    trainable: false,
                });
            }
            out.push(TensorSpec {
                name: format!("{prefix}.B"),
                shape: vec![width, 4],
                dtype: "F32".into(),
                trainable: true,
            });
        }
    }
    out
}

pub fn test_schema_digest() -> Result<Sha256Digest> {
    let schema = test_tensor_specs(true)
        .into_iter()
        .map(|s| (s.name, json!(s.shape)))
        .collect::<Map<_, _>>();
    let bytes = serde_json::to_vec(&json!({
        "profile":TEST_PROFILE, "rank":4, "alpha":8, "schema":schema,
        "layout":"torch:A[r,in],B[out,r];le-f32"
    }))
    .map_err(|_| KvalahError::new(ErrorCode::Internal, "could not encode the lab schema"))?;
    hash_json(&bytes, Limits::default())
}
