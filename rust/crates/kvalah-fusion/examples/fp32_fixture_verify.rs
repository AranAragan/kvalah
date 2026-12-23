//! Verifies the existing synthetic FP32 CPU parity fixture from numeric observations.

use kvalah_protocol::hash::sha256;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    env, fs,
    io::{self, Read},
    path::Path,
};

const REFERENCE: &[u8] = include_bytes!("fixtures/fp32_parity_reference.json");
const REFERENCE_SHA256: &str = "8c11c23bdd1c363ef121ad5b55d597ab4f8029c0f32700c2d5888c6f10f1470f";
const ATOL: f64 = 2e-7;
const RTOL: f64 = 2e-5;
const INPUT_LIMIT: u64 = 1024 * 1024;

type Matrix = Vec<Vec<f64>>;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    index: u8,
    tokens: u32,
    loss: f64,
    forward: Vec<Matrix>,
    gradient: Matrix,
    clipped: Matrix,
    b: Matrix,
    m: Matrix,
    v: Matrix,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    schema: u8,
    frozen_a_sha256: String,
    steps: Vec<Step>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct MeasuredStep {
    frozen_a_sha256: String,
    values: Step,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Parameters {
    a: String,
    b: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Backend {
    backend: String,
    device: String,
    steps: Vec<MeasuredStep>,
    checkpoint_sha256: String,
    before_reload: Parameters,
    after_reload: Parameters,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Witness {
    schema: u8,
    backends: Vec<Backend>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Footprint {
    baseline: u64,
    peak: u64,
    sample: u64,
}

impl Footprint {
    fn valid(&self) -> bool {
        self.baseline > 0 && self.sample > 0 && self.peak >= self.baseline.max(self.sample)
    }
}

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

fn close(actual: f64, expected: f64) -> bool {
    actual.is_finite()
        && expected.is_finite()
        && (actual - expected).abs() <= ATOL + RTOL * expected.abs()
}

fn compare_matrix(actual: &[Vec<f64>], expected: &[Vec<f64>], field: &str) -> io::Result<()> {
    if actual.len() != expected.len() {
        return Err(invalid(format!("{field}: different row count")));
    }
    for (row, (actual, expected)) in actual.iter().zip(expected).enumerate() {
        if actual.len() != expected.len() {
            return Err(invalid(format!(
                "{field}: different column count in row {row}"
            )));
        }
        if let Some(column) = actual
            .iter()
            .zip(expected)
            .position(|(&a, &b)| !close(a, b))
        {
            return Err(invalid(format!(
                "{field}: difference at [{row}, {column}] exceeds tolerance"
            )));
        }
    }
    Ok(())
}

fn compare_step(actual: &MeasuredStep, expected: &Step, frozen_a: &str) -> io::Result<()> {
    let step = &actual.values;
    if step.index != expected.index
        || step.tokens != expected.tokens
        || actual.frozen_a_sha256 != frozen_a
    {
        return Err(invalid("step order, token count or frozen adapter differs"));
    }
    if !close(step.loss, expected.loss) {
        return Err(invalid("loss exceeds tolerance"));
    }
    if step.forward.len() != expected.forward.len() {
        return Err(invalid("forward example count differs"));
    }
    for (index, (actual, expected)) in step.forward.iter().zip(&expected.forward).enumerate() {
        compare_matrix(actual, expected, &format!("forward {index}"))?;
    }
    for (name, actual, expected) in [
        ("gradient", &step.gradient, &expected.gradient),
        ("clipped", &step.clipped, &expected.clipped),
        ("parameters", &step.b, &expected.b),
        ("first moment", &step.m, &expected.m),
        ("second moment", &step.v, &expected.v),
    ] {
        compare_matrix(actual, expected, name)?;
    }
    Ok(())
}

fn digest_field(field: &str) -> bool {
    field.len() == 64
        && field
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn matrix_digest(matrix: &[Vec<f64>]) -> String {
    let bytes: Vec<_> = matrix
        .iter()
        .flatten()
        .flat_map(|&number| (number as f32).to_le_bytes())
        .collect();
    sha256(&bytes).to_string()
}

fn compare(witness: &Witness, reference: &Reference) -> io::Result<()> {
    if witness.schema != 1
        || reference.schema != 1
        || reference.steps.len() != 4
        || witness.backends.len() != 2
    {
        return Err(invalid("wrong FP32 fixture schema or backend count"));
    }
    for (backend, expected) in witness.backends.iter().zip(["torch", "mlx"]) {
        if backend.backend != expected
            || backend.device != "cpu"
            || backend.steps.len() != reference.steps.len()
        {
            return Err(invalid(format!("missing CPU observations for {expected}")));
        }
        for (observed, step) in backend.steps.iter().zip(&reference.steps) {
            compare_step(observed, step, &reference.frozen_a_sha256)
                .map_err(|error| invalid(format!("{expected} step {}: {error}", step.index)))?;
        }
        let last = &backend.steps.last().expect("four fixture steps").values.b;
        if !digest_field(&backend.checkpoint_sha256)
            || backend.before_reload.a != reference.frozen_a_sha256
            || backend.before_reload.b != matrix_digest(last)
            || backend.before_reload != backend.after_reload
        {
            return Err(invalid(format!("{expected}: checkpoint reload differs")));
        }
    }
    Ok(())
}

fn reference() -> io::Result<Reference> {
    if sha256(REFERENCE).to_string() != REFERENCE_SHA256 {
        return Err(invalid("frozen FP32 reference digest differs"));
    }
    Ok(serde_json::from_slice(REFERENCE)?)
}

fn read_input(path: &Path) -> io::Result<Vec<u8>> {
    let mut input = Vec::new();
    fs::File::open(path)?
        .take(INPUT_LIMIT + 1)
        .read_to_end(&mut input)?;
    if input.len() as u64 > INPUT_LIMIT {
        return Err(invalid("FP32 evidence exceeds fixture input limit"));
    }
    Ok(input)
}

fn main() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let [Some(path), Some(memory), None] = [args.next(), args.next(), args.next()] else {
        return Err(invalid(
            "expected the FP32 CPU witness and Darwin footprint",
        ));
    };
    let input = read_input(Path::new(&path))?;
    let witness: Witness = serde_json::from_slice(&input)?;
    let reference = reference()?;
    compare(&witness, &reference)?;
    let memory = read_input(Path::new(&memory))?;
    let footprint: Footprint = serde_json::from_slice(&memory)?;
    if !footprint.valid() {
        return Err(invalid("Darwin footprint is missing or inconsistent"));
    }
    serde_json::to_writer_pretty(
        io::stdout().lock(),
        &json!({
            "schema": 1,
            "fixture": "fp32_cpu_parity",
            "backends": ["torch", "mlx"],
            "steps_per_backend": reference.steps.len(),
            "rtol": RTOL,
            "atol": ATOL,
            "reference_sha256": REFERENCE_SHA256,
            "witness_sha256": sha256(&input).to_string(),
            "footprint_sha256": sha256(&memory).to_string(),
            "footprint": footprint,
            "checkpoint_reload_matches": true,
        }),
    )?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_shape_order_token_cost_and_exact_reload() -> io::Result<()> {
        let reference = reference()?;
        let steps: Vec<_> = reference
            .steps
            .iter()
            .map(|step| MeasuredStep {
                frozen_a_sha256: reference.frozen_a_sha256.clone(),
                values: step.clone(),
            })
            .collect();
        let reloaded = Parameters {
            a: reference.frozen_a_sha256.clone(),
            b: matrix_digest(&steps.last().unwrap().values.b),
        };
        let make = |backend| Backend {
            backend,
            device: "cpu".into(),
            steps: steps.clone(),
            checkpoint_sha256: "9".repeat(64),
            before_reload: reloaded.clone(),
            after_reload: reloaded.clone(),
        };
        let mut witness = Witness {
            schema: 1,
            backends: vec![make("torch".into()), make("mlx".into())],
        };
        compare(&witness, &reference)?;
        witness.backends[0].after_reload.b = "a".repeat(64);
        assert!(compare(&witness, &reference).is_err());
        witness.backends[0].after_reload = reloaded;
        witness.backends[1].steps[0].values.forward[0][0][0] += 0.01;
        assert!(compare(&witness, &reference).is_err());
        witness.backends[1].steps[0] = steps[0].clone();
        witness.backends[1].steps[0].values.tokens += 1;
        assert!(compare(&witness, &reference).is_err());
        witness.backends[1].steps[0] = steps[0].clone();
        witness.backends[1].steps.swap(0, 1);
        assert!(compare(&witness, &reference).is_err());
        Ok(())
    }

    #[test]
    fn receives_a_positive_consistent_physical_footprint() {
        let mut footprint = Footprint {
            baseline: 100,
            peak: 110,
            sample: 105,
        };
        assert!(footprint.valid());
        footprint.peak = 104;
        assert!(!footprint.valid());
        footprint.baseline = 0;
        footprint.peak = 110;
        assert!(!footprint.valid());
    }
}
