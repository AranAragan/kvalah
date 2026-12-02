//! Local differential-test entry point. It only validates inputs and plans.

use kvalah_core::{
    AssignmentId, DeviceId, ErrorCode, KvalahError, Result, Sha256Digest, Timestamp,
};
use kvalah_fusion::{evaluation, round};
use kvalah_protocol::dto::{Backend, EvaluationOperation};
use kvalah_security::{EvaluationScope, PublicIdentity};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{self, BufRead, Read, Write};

#[derive(Deserialize)]
struct Slots {
    binding: round::Binding,
    registry: Vec<round::WorkerSnapshot>,
    approved: Option<Sha256Digest>,
    now_ms: u64,
    allow_waiting: bool,
}

#[derive(Deserialize)]
struct Approved {
    envelope: String,
    trusted_at: Timestamp,
}

#[derive(Deserialize)]
struct Eval {
    envelope: String,
    coordinator_key: String,
    worker_key: String,
    device: DeviceId,
    assignment: AssignmentId,
    evaluation_id: String,
    operation: EvaluationOperation,
    backend: Backend,
    model: Sha256Digest,
    runtime: Value,
    at: Timestamp,
    receipt: Option<String>,
    calibration: Option<Approved>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Job {
    SignTraining {
        assignment: String,
        authority: String,
        device: DeviceId,
        fixture_signer: String,
        at: Timestamp,
        output: Sha256Digest,
        record: Value,
    },
    VerifyTraining {
        manifest: Value,
        receipt: String,
        worker_key: String,
        output: Sha256Digest,
        tokens: u64,
    },
    Scale {
        input: Value,
    },
    Engram {
        tokens: Vec<u32>,
        order: usize,
        buckets: u32,
        seed: u32,
    },
    TrainingArchive {
        assignment: String,
        authority: String,
        device: DeviceId,
        parent: Sha256Digest,
        shard: Sha256Digest,
        result: Sha256Digest,
        tokens: u64,
        receipt: Option<Value>,
        worker_key: String,
    },
    Plan {
        planner: round::Planner,
        offset: usize,
        train_count: usize,
        rows: Vec<round::TrainRow>,
        slots: Option<Box<Slots>>,
    },
    Evaluate {
        job: Box<Eval>,
    },
    Quality {
        rule: round::QualityRule,
        dataset: Sha256Digest,
        train: Sha256Digest,
        tokens: u64,
        control: evaluation::ValidationScore,
        candidate: evaluation::ValidationScore,
        references: Vec<evaluation::ValidationReference>,
    },
}

fn execute(job: Job) -> Result<Value> {
    match job {
        Job::SignTraining {
            assignment,
            authority,
            device,
            fixture_signer,
            at,
            output,
            record,
        } => {
            let keys =
                kvalah_security::SyntheticSecretStore::from_pkcs8_b64(device, &fixture_signer)?;
            let receipt = kvalah_fusion::training_evidence::sign_receipt(
                assignment.as_bytes(),
                &PublicIdentity::from_spki_b64(&authority)?,
                &keys,
                at,
                output,
                &record,
            )?;
            Ok(json!({"status":"PASS","receipt":receipt}))
        }
        Job::VerifyTraining {
            manifest,
            receipt,
            worker_key,
            output,
            tokens,
        } => {
            let verified = kvalah_fusion::training_evidence::verify_wire_receipt(
                &manifest,
                receipt.as_bytes(),
                &PublicIdentity::from_spki_b64(&worker_key)?,
                output,
                tokens,
            )?;
            Ok(json!({"status":"PASS","sha256":verified.digest()}))
        }
        Job::Scale { input } => Ok(
            json!({"status":"PASS","estimate":kvalah_fusion::research::scale(&input)?,"capabilities":kvalah_fusion::research::capabilities()}),
        ),
        Job::Engram {
            tokens,
            order,
            buckets,
            seed,
        } => Ok(
            json!({"status":"PASS","bucket":kvalah_fusion::research::engram_bucket(&tokens,order,buckets,seed)?}),
        ),
        Job::TrainingArchive {
            assignment,
            authority,
            device,
            parent,
            shard,
            result,
            tokens,
            receipt,
            worker_key,
        } => {
            let proof = kvalah_security::verify_envelope(
                assignment.as_bytes(),
                &PublicIdentity::from_spki_b64(&authority)?,
            )?;
            let m: Value = serde_json::from_slice(proof.canonical_payload()).map_err(|_| {
                KvalahError::new(ErrorCode::InvalidSchema, "invalid training assignment")
            })?;
            if proof.kind() != &kvalah_security::EnvelopeKind::Manifest
                || m["kind"] != "worker-task"
                || m["device"] != json!(device)
                || m["parent"] != json!(parent)
                || m["expected_tokens"] != tokens
                || !m["artifacts"].as_array().is_some_and(|a| {
                    a.iter()
                        .any(|a| a["kind"] == "train" && a["sha256"] == json!(shard))
                })
            {
                return Err(KvalahError::new(
                    ErrorCode::ForbiddenScope,
                    "historical training assignment differs from recorded scope",
                ));
            }
            let signed = receipt
                .map(|r| {
                    kvalah_fusion::training_evidence::verify_receipt(
                        &m,
                        &r,
                        &PublicIdentity::from_spki_b64(&worker_key)?,
                        result,
                        tokens,
                    )
                    .map(|r| r.digest())
                })
                .transpose()?;
            Ok(
                json!({"status":"PASS","assignment_sha256":kvalah_protocol::hash::sha256(proof.canonical_payload()),"receipt_sha256":signed}),
            )
        }
        Job::Plan {
            planner,
            offset,
            train_count,
            rows,
            slots,
        } => {
            let planned = round::plan(&planner, train_count, |start, count| {
                let next = start
                    .checked_sub(offset)
                    .and_then(|begin| rows.get(begin..begin + count))
                    .ok_or_else(|| {
                        KvalahError::new(
                            ErrorCode::DatasetInvalid,
                            "provided Train rows do not cover requested range",
                        )
                    })?;
                Ok(next.to_vec())
            })?;
            let Some(data) = planned else {
                return Ok(json!({"status":"PASS","planned":null}));
            };
            let Some(args) = slots else {
                return Ok(json!({"status":"PASS","planned":data}));
            };
            let preview = round::preview(args.binding, &data, &args.registry)?;
            if let Some(approved) = args.approved {
                let confirmed = preview.confirm(approved, args.now_ms, args.allow_waiting)?;
                return Ok(json!({"status":"PASS","planned":data,"confirmed":confirmed}));
            }
            Ok(json!({"status":"PASS","planned":data,"preview":preview}))
        }
        Job::Evaluate { job: e } => {
            let coordinator = PublicIdentity::from_spki_b64(&e.coordinator_key)?;
            let worker = PublicIdentity::from_spki_b64(&e.worker_key)?;
            let scope = EvaluationScope {
                device: &e.device,
                assignment: &e.assignment,
                evaluation_id: &e.evaluation_id,
                operation: e.operation,
                backend: &e.backend,
                model: e.model,
            };
            let assignment = evaluation::verify_assignment(
                e.envelope.as_bytes(),
                &coordinator,
                &scope,
                e.at,
                &e.runtime,
            )?;
            let compiled = e
                .receipt
                .as_ref()
                .map(|receipt| assignment.verify_receipt(receipt.as_bytes(), &worker))
                .transpose()?;
            let calibration = e
                .calibration
                .as_ref()
                .map(|input| {
                    evaluation::verify_calibration(
                        input.envelope.as_bytes(),
                        &worker,
                        e.device.as_str(),
                        e.at,
                    )
                })
                .transpose()?;
            let approved =
                calibration
                    .as_ref()
                    .zip(e.calibration.as_ref())
                    .map(|(proof, input)| evaluation::ApprovedCalibration {
                        proof,
                        trusted_at: input.trusted_at,
                    });
            let requirements = evaluation::requirements(&assignment, approved, e.at)?;
            Ok(
                json!({"status":"PASS","receipt":compiled,"requirements":requirements,"calibration":calibration}),
            )
        }
        Job::Quality {
            rule,
            dataset,
            train,
            tokens,
            control,
            candidate,
            references,
        } => {
            let assessment = evaluation::quality_gate(
                &rule,
                dataset,
                train,
                tokens,
                &control,
                &candidate,
                &references,
            )?;
            Ok(json!({"status":"PASS","assessment":assessment}))
        }
    }
}

fn main() -> io::Result<()> {
    const MAX: u64 = 16 * 1024 * 1024;
    let mut stream = io::BufReader::new(io::stdin().lock());
    let mut out = io::stdout().lock();
    loop {
        let mut line = Vec::new();
        if (&mut stream).take(MAX + 1).read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if line.len() as u64 > MAX {
            return Err(io::Error::other("Fusion control fixture exceeds bound"));
        }
        let result = serde_json::from_slice::<Job>(&line)
            .map_err(|_| {
                KvalahError::new(ErrorCode::InvalidSchema, "invalid Fusion control fixture")
            })
            .and_then(execute);
        let result = match result {
            Ok(value) => value,
            Err(e) => json!({"status":"REJECTED","code":e.code,"message":e.message}),
        };
        writeln!(out, "{result}")?;
        out.flush()?;
    }
    Ok(())
}
