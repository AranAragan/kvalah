#![forbid(unsafe_code)]

mod benchmark;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use kvalah_core::{ErrorCode, KvalahError, Result};
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    dto::*,
    hash::{hash_json, sha256, sha256_file},
    signing::{
        coordinator_request_target, kc2_signing_bytes, verify_ed25519_spki, verify_signed_json,
    },
    tensors::{
        Layout, Metadata, Tensor, TensorSpec, header_from_bytes, verify_file, write_tensors,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env,
    fs::File,
    io::{Cursor, Read},
    path::Path,
};

const MAX_INPUT: u64 = 32 << 20;
const USAGE: &str = "\
usage: kvalah-ctl candidate CASES
       kvalah-ctl hash-file FILE
       kvalah-ctl inspect-checkpoint FILE
       kvalah-ctl reencode-checkpoint FILE
       kvalah-ctl bench FIXTURE ITERATIONS";

#[derive(Deserialize)]
struct Case {
    id: String,
    #[serde(flatten)]
    operation: Operation,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum WireLayout {
    Legacy,
    Fusion,
}

impl From<WireLayout> for Layout {
    fn from(value: WireLayout) -> Self {
        match value {
            WireLayout::Legacy => Layout::Legacy,
            WireLayout::Fusion => Layout::Fusion,
        }
    }
}

#[derive(Deserialize)]
struct TensorInput {
    name: String,
    shape: Vec<u64>,
    data_b64: Option<String>,
    zero_words: Option<usize>,
}

impl TensorInput {
    fn load(&self) -> Result<Vec<u8>> {
        match (&self.data_b64, self.zero_words) {
            (Some(data), None) => raw(data),
            (None, Some(count)) if count <= MAX_INPUT as usize / 4 => Ok(vec![0; count * 4]),
            _ => Err(KvalahError::new(
                ErrorCode::InvalidSchema,
                "specify one bounded tensor input",
            )),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Operation {
    Canonical {
        data_b64: String,
    },
    CanonicalHash {
        data_b64: String,
    },
    Sha256 {
        data_b64: String,
    },
    Target {
        target: String,
    },
    Kc2 {
        method: String,
        target: String,
        body_b64: String,
        timestamp: kvalah_core::Timestamp,
        nonce: String,
        device_id: kvalah_core::DeviceId,
    },
    Ed25519 {
        key: String,
        signature: String,
        data_b64: String,
        canonical: bool,
    },
    Errors,
    TensorWrite {
        layout: WireLayout,
        tensors: Vec<TensorInput>,
        metadata: Option<Metadata>,
        #[serde(default)]
        digest_only: bool,
    },
    TensorHeader {
        data_b64: String,
    },
    TensorVerify {
        layout: WireLayout,
        data_b64: String,
        schema: Option<Vec<TensorSpec>>,
    },
    Dto {
        schema: String,
        data_b64: String,
    },
    Renew {
        data_b64: String,
    },
}

#[derive(Serialize)]
struct Observation {
    id: String,
    outcome: Outcome,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Outcome {
    Value {
        ok: bool,
        value: Value,
    },
    Error {
        ok: bool,
        code: ErrorCode,
        status: u16,
    },
}

impl From<Result<Value>> for Outcome {
    fn from(value: Result<Value>) -> Self {
        match value {
            Ok(value) => Self::Value { ok: true, value },
            Err(error) => Self::Error {
                ok: false,
                code: error.code,
                status: error.code.http_status(),
            },
        }
    }
}

fn raw(data: &str) -> Result<Vec<u8>> {
    STANDARD
        .decode(data)
        .map_err(|_| KvalahError::new(ErrorCode::InvalidSchema, "invalid base64 input"))
}

fn serialize<T: Serialize>(value: T) -> Result<Value> {
    serde_json::to_value(value)
        .map_err(|error| KvalahError::new(ErrorCode::Internal, error.to_string()))
}

fn encoded(data: &[u8]) -> Value {
    json!({ "bytes_b64": STANDARD.encode(data), "sha256": sha256(data) })
}

fn dto(schema: &str, bytes: &[u8]) -> Result<Value> {
    macro_rules! typed {
        ($ty:ty) => {
            serialize(decode::<$ty>(bytes, Limits::default())?)
        };
    }
    match schema {
        "health" => typed!(Health),
        "session" => typed!(DeviceSession),
        "error" => typed!(ErrorEnvelope),
        "heartbeat" => typed!(Heartbeat),
        "capabilities" => typed!(DeviceCapabilities),
        "compute_assignment" => typed!(SignedAssignment<ComputeAssignment>),
        "fusion_assignment" => typed!(SignedAssignment<FusionAssignment>),
        "runtime_evidence" => {
            let runtime = decode::<RuntimeEvidence>(bytes, Limits::default())?
                .into_dev8_runtime()
                .ok_or_else(|| {
                    KvalahError::new(ErrorCode::InvalidSchema, "incompatible runtime evidence")
                })?;
            serialize(runtime)
        }
        "artifact" => {
            let artifact = decode::<StreamedArtifact>(bytes, Limits::default())?;
            if !artifact.valid_layout() {
                return Err(KvalahError::new(
                    ErrorCode::InvalidSchema,
                    "invalid streamed artifact layout",
                ));
            }
            serialize(artifact)
        }
        "dataset" => typed!(DatasetManifest),
        "cursor" => typed!(kvalah_core::TrainCursor),
        "contract" => typed!(TrainingContract),
        "training_receipt" => typed!(SignedReceipt<TrainingReceipt>),
        "evaluation_assignment" => typed!(SignedAssignment<EvaluationContract>),
        "evaluation_receipt" => typed!(SignedReceipt<EvaluationReceipt>),
        "memory_calibration" => typed!(SignedCalibration),
        "governor_event" => typed!(GovernorEvent),
        "step" => typed!(StepTelemetry),
        "renew_diagnostics" => typed!(RenewDiagnostics),
        "desktop_rpc" => typed!(DesktopRpc),
        "offload" => {
            let message = decode::<OffloadMessage>(bytes, Limits::default())?;
            message.validate()?;
            serialize(message)
        }
        "sidecar_command" => typed!(SidecarCommand),
        "sidecar_message" => typed!(SidecarMessage),
        "sidecar_trace" => typed!(Vec<SidecarMessage>),
        _ => Err(KvalahError::new(
            ErrorCode::InvalidSchema,
            "unknown fixture DTO",
        )),
    }
}

fn observe(operation: Operation) -> Result<Value> {
    let limits = Limits::default();
    match operation {
        Operation::Canonical { data_b64 } => {
            Ok(encoded(&canonical_json(&raw(&data_b64)?, limits)?))
        }
        Operation::CanonicalHash { data_b64 } => serialize(hash_json(&raw(&data_b64)?, limits)?),
        Operation::Sha256 { data_b64 } => serialize(sha256(&raw(&data_b64)?)),
        Operation::Target { target } => serialize(coordinator_request_target(&target)?),
        Operation::Kc2 {
            method,
            target,
            body_b64,
            timestamp,
            nonce,
            device_id,
        } => Ok(encoded(&kc2_signing_bytes(
            &method,
            &target,
            &raw(&body_b64)?,
            timestamp,
            &nonce,
            &device_id,
        )?)),
        Operation::Ed25519 {
            key,
            signature,
            data_b64,
            canonical,
        } => {
            let bytes = raw(&data_b64)?;
            if canonical {
                verify_signed_json(&key, &bytes, &signature, limits)?;
            } else {
                verify_ed25519_spki(&key, &bytes, &signature)?;
            }
            Ok(Value::Bool(true))
        }
        Operation::Errors => {
            let map: serde_json::Map<String, Value> = ErrorCode::ALL
                .iter()
                .map(|code| (code.name().to_owned(), json!(code.http_status())))
                .collect();
            Ok(Value::Object(map))
        }
        Operation::TensorWrite {
            layout,
            tensors,
            metadata,
            digest_only,
        } => {
            let data = tensors
                .iter()
                .map(TensorInput::load)
                .collect::<Result<Vec<_>>>()?;
            let tensors: Vec<_> = tensors
                .iter()
                .zip(&data)
                .map(|(t, data)| Tensor {
                    name: &t.name,
                    shape: &t.shape,
                    data,
                })
                .collect();
            let mut result = Vec::new();
            write_tensors(
                &mut result,
                &tensors,
                layout.into(),
                metadata.as_ref(),
                MAX_INPUT,
            )?;
            Ok(if digest_only {
                json!({"sha256":sha256(&result), "bytes":result.len()})
            } else {
                encoded(&result)
            })
        }
        Operation::TensorHeader { data_b64 } => {
            let header = header_from_bytes(&raw(&data_b64)?, Layout::Legacy, MAX_INPUT)?;
            let metadata = header
                .metadata
                .map(|m| m.into_iter().collect::<std::collections::BTreeMap<_, _>>());
            let ranges: serde_json::Map<String, Value> = header
                .tensors
                .into_iter()
                .map(|t| {
                    (
                        t.name,
                        json!({ "shape": t.shape, "start": t.start, "end": t.start + t.bytes }),
                    )
                })
                .collect();
            Ok(json!({ "metadata": metadata, "tensors": ranges }))
        }
        Operation::TensorVerify {
            layout,
            data_b64,
            schema,
        } => {
            let bytes = raw(&data_b64)?;
            serialize(verify_file(
                &mut Cursor::new(&bytes),
                bytes.len() as u64,
                layout.into(),
                schema.as_deref(),
            )?)
        }
        Operation::Dto { schema, data_b64 } => dto(&schema, &raw(&data_b64)?),
        Operation::Renew { data_b64 } => {
            let sample = decode::<RenewDiagnostics>(&raw(&data_b64)?, limits)?;
            serialize(sample.category())
        }
    }
}

fn load(path: &str) -> std::result::Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut input = Vec::new();
    File::open(path)?
        .take(MAX_INPUT + 1)
        .read_to_end(&mut input)?;
    if input.len() as u64 > MAX_INPUT {
        return Err("fixture exceeds CLI input limit".into());
    }
    Ok(input)
}

fn run() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    let result = match args.as_slice() {
        [mode, path] if mode == "candidate" => {
            let cases: Vec<Case> = serde_json::from_slice(&load(path)?)?;
            let observations: Vec<_> = cases
                .into_iter()
                .map(|case| Observation {
                    id: case.id,
                    outcome: observe(case.operation).into(),
                })
                .collect();
            serde_json::to_value(observations)?
        }
        [mode, path] if mode == "hash-file" => json!(sha256_file(path)?),
        [mode, path] if mode == "inspect-checkpoint" => {
            let file = Path::new(path);
            let stat = file.symlink_metadata()?;
            if !stat.is_file() {
                return Err("checkpoint must be a regular file".into());
            }
            json!(verify_file(
                &mut File::open(file)?,
                stat.len(),
                Layout::Legacy,
                None
            )?)
        }
        [mode, path] if mode == "reencode-checkpoint" => {
            let input = load(path)?;
            let header = header_from_bytes(&input, Layout::Legacy, MAX_INPUT)?;
            let tensors: Vec<_> = header
                .tensors
                .iter()
                .map(|extent| {
                    let start = extent.start as usize;
                    let end = start + extent.bytes as usize;
                    Tensor {
                        name: &extent.name,
                        shape: &extent.shape,
                        data: &input[start..end],
                    }
                })
                .collect();
            let mut encoded = Vec::new();
            write_tensors(
                &mut encoded,
                &tensors,
                Layout::Legacy,
                header.metadata.as_ref(),
                MAX_INPUT,
            )?;
            json!({
                "sha256": sha256(&encoded),
                "bytes": encoded.len(),
                "same_bytes": input == encoded,
            })
        }
        [mode, path, iterations] if mode == "bench" => {
            benchmark::run(&load(path)?, iterations.parse()?)?
        }
        _ => return Err(USAGE.into()),
    };
    serde_json::to_writer(std::io::stdout().lock(), &result)?;
    println!();
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
