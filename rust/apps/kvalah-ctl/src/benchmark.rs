use base64::{Engine as _, engine::general_purpose::STANDARD};
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    hash::sha256,
    signing::verify_ed25519_spki,
    tensors::{Layout, Tensor, header_from_bytes, write_tensors},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{hint::black_box, time::Instant};

#[derive(Deserialize)]
struct Inputs {
    canonical: String,
    hash_bytes: usize,
    tensor_side: usize,
    ed25519: SignedInput,
}

#[derive(Deserialize)]
struct SignedInput {
    key: String,
    signature: String,
    message_b64: String,
}

fn measure<T>(iterations: usize, mut op: impl FnMut() -> T) -> Value {
    for _ in 0..50 {
        black_box(op());
    }
    let started = Instant::now();
    let mut times: Vec<_> = (0..iterations)
        .map(|_| {
            let begin = Instant::now();
            black_box(op());
            begin.elapsed().as_nanos()
        })
        .collect();
    let wall_ns = started.elapsed().as_nanos();
    times.sort_unstable();
    let percentile = |p: usize| times[(iterations * p).div_ceil(100) - 1];
    json!({ "iterations":iterations, "p50_ns":percentile(50), "p95_ns":percentile(95),
            "p99_ns":percentile(99), "wall_ns":wall_ns, "ops_per_second":iterations as f64 * 1e9 / wall_ns as f64 })
}

pub fn run(
    spec: &[u8],
    iterations: usize,
) -> std::result::Result<Value, Box<dyn std::error::Error>> {
    let inputs: Inputs = serde_json::from_slice(spec)?;
    if !(1..=100_000).contains(&iterations)
        || inputs.hash_bytes > 16 << 20
        || !(1..=256).contains(&inputs.tensor_side)
    {
        return Err("invalid benchmark fixture bounds".into());
    }
    let text = inputs.canonical.as_bytes();
    let bytes: Vec<_> = (0..inputs.hash_bytes)
        .map(|i| ((i * 131 + 17) & 255) as u8)
        .collect();
    let numbers: Vec<_> = (0..inputs.tensor_side.pow(2))
        .flat_map(|i| (((i % 251) as i32 - 125) as f32 / 16.0).to_le_bytes())
        .collect();
    let dims = [inputs.tensor_side as u64; 2];
    let tensors: Vec<_> = ["bench.A", "bench.B"]
        .into_iter()
        .map(|name| Tensor {
            name,
            shape: &dims,
            data: &numbers,
        })
        .collect();
    let mut serialized = Vec::new();
    write_tensors(&mut serialized, &tensors, Layout::Legacy, None, 1 << 20)?;
    let canonical = canonical_json(text, Limits::default())?;
    let signature = inputs.ed25519;
    let signed_message = STANDARD.decode(&signature.message_b64)?;
    let signed_fixture = [
        signature.key.as_bytes(),
        &[0],
        signature.signature.as_bytes(),
        &[0],
        &signed_message,
    ]
    .concat();
    let canonical_stat = measure(iterations, || {
        canonical_json(black_box(text), Limits::default()).expect("prevalidated input")
    });
    let sha_stat = measure(iterations, || sha256(black_box(&bytes)));
    let write_stat = measure(iterations, || {
        let mut result = Vec::new();
        write_tensors(
            &mut result,
            black_box(&tensors),
            Layout::Legacy,
            None,
            1 << 20,
        )
        .expect("prevalidated input");
        result
    });
    let read_stat = measure(iterations, || {
        header_from_bytes(black_box(&serialized), Layout::Legacy, 1 << 20)
            .expect("prevalidated input")
    });
    let decode_stat = measure(iterations, || {
        let input = black_box(&serialized);
        let header = header_from_bytes(input, Layout::Legacy, 1 << 20).expect("prevalidated input");
        let tensors: Vec<_> = header
            .tensors
            .into_iter()
            .map(|tensor| {
                let start = tensor.start as usize;
                let end = start + tensor.bytes as usize;
                (tensor.name, tensor.shape, input[start..end].to_vec())
            })
            .collect();
        (header.metadata, tensors)
    });
    let verify_stat = measure(iterations, || {
        let key = black_box(&signature.key);
        let message = black_box(&signed_message);
        let signature = black_box(&signature.signature);
        verify_ed25519_spki(key, message, signature).expect("prevalidated signature");
        true
    });
    Ok(json!({
        "inputs":{"canonical_sha256":sha256(&canonical),"hash_sha256":sha256(&bytes),"tensor_sha256":sha256(&serialized),
            "signature_fixture_sha256":sha256(&signed_fixture),"hash_bytes":bytes.len(),"tensor_bytes":serialized.len()},
        "operations": {"canonical_json":canonical_stat,"sha256":sha_stat,"legacy_write":write_stat,
            "legacy_header_read":read_stat,"legacy_decode":decode_stat,"ed25519_verify":verify_stat}
    }))
}
