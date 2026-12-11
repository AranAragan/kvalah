//! Opt-in, loopback laboratory Validator for the registered tiny CPU profile.
//! The local control interface can select an interpreter and model, never submit scores.
use super::*;
use kvalah_governor::{Governor, Ledger, Moment, PermitRequest, Phase, Policy, Sensors};
use kvalah_protocol::{dto::Backend, legacy::TEST_PROFILE};
use kvalah_python::{Config, Supervisor, identity};
use kvalah_scheduler::{DeviceSnapshot, MemoryPressure, Requirement, Workload};
use std::{
    fs::{self, File},
    io::{Read, copy},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CpuValidatorConfig {
    python: PathBuf,
    python_root: PathBuf,
    model_dir: PathBuf,
    app_version: String,
    policy: Policy,
    sensors: Sensors,
    consent: bool,
    #[serde(default)]
    unix_guard: Option<PathBuf>,
}

struct Sample {
    binding: Value,
    expert: Value,
    rows: Sha256Digest,
    checkpoint: Sha256Digest,
    model: Sha256Digest,
    context: u16,
    ram: u64,
    validation_tokens: u64,
    stored_file: bool,
}

fn map_python(e: kvalah_python::Error) -> KvalahError {
    err(
        e.code().parse().unwrap_or(ErrorCode::Unavailable),
        "local CPU Validation Sidecar refused operation",
    )
}
fn io(_: std::io::Error) -> KvalahError {
    err(
        ErrorCode::Unavailable,
        "cannot stage scoped local Validation inputs",
    )
}
fn invalid() -> KvalahError {
    err(
        ErrorCode::InvalidSchema,
        "invalid local CPU Validation fixture",
    )
}

impl Coordinator {
    pub async fn finish_cpu_validation(
        &self,
        id: String,
        config: CpuValidatorConfig,
    ) -> Result<Value> {
        self.training_ready()?;
        if !config.consent {
            return Err(err(
                ErrorCode::ConsentRequired,
                "local CPU Validation requires consent",
            ));
        }
        // This guard also prevents simultaneous materialisation/reduction of a different run.
        let _exclusive = self.fusion_reducer.lock().await;
        let run = id.clone();
        let prior=self.store.read(Store::Fusion,move|db|{
            let r=active_run(db,&run)?;
            let assessment=&r.config["lastEvaluated"];
            let proof=&assessment["local_cpu_attestation"];
            Ok(if matches!(r.status.as_str(),"VALIDATED"|"REJECTED_QUALITY")&&proof.is_object()&&
                assessment["sha256"]==r.config["evaluation"]["checkpoint"]{
                Some((json!({"id":run,"status":r.status,"assessment":assessment,"accepted_position":r.config["acceptedPosition"]}),proof.clone()))
            }else{None})
        })?.resolve().await?;
        if let Some((round, attestation)) = prior {
            let key = PublicIdentity::from_spki_b64(&self.identity.public)?;
            let proof = verify_envelope(&canonical(&attestation)?, &key)?;
            if proof.kind() != &EnvelopeKind::Record
                || attestation["record"]["binding"]["checkpoint_sha256"]
                    != round["assessment"]["sha256"]
                || round["assessment"]["evaluation_id"]
                    != format!("local-cpu-{}", sha256(&canonical(&attestation)?))
            {
                return Err(err(
                    ErrorCode::HashMismatch,
                    "saved local Validation evidence changed",
                ));
            }
            return Ok(
                json!({"round":round,"attestation":attestation,"public_key":self.identity.public}),
            );
        }
        let run = id.clone();
        let input=self.training_write(move|tx,coord|{
            let r=active_run(tx,&run)?;
            if r.status!="EVALUATING" || r.config["backend"]!="torch-cpu-test"{return Err(err(ErrorCode::ForbiddenScope,"only pending tiny CPU rounds can use the local Validator"));}
            let v=&r.config["validationContract"];let pin=&r.config["evaluation"];
            let (raw,registered):(String,String)=coord.query_row("SELECT manifest,manifest_hash FROM datasets WHERE id=?",
                [r.config["dataset"].as_str().ok_or_else(invalid)?],|q|Ok((q.get(0)?,q.get(1)?))).map_err(sql_error)?;
            let dataset:Value=decode(&raw)?;
            let model:Sha256Digest=safe(&v["control_model_sha256"])?;
            let variant:String=coord.query_row("SELECT manifest FROM model_variants WHERE profile_id=? AND variant_id='cpu-test' AND provenance='verified' AND files_digest=?",
                params![TEST_PROFILE,model.to_string()],|q|q.get(0)).optional().map_err(sql_error)?.ok_or_else(invalid)?;
            if dataset["profile_id"]!=TEST_PROFILE||!dataset["group_audit"].is_object()||sha256(&canonical(&dataset)?)!=r.spec.dataset_sha256||
                registered!=r.spec.dataset_sha256.to_string()||decode::<Value>(&variant)?["fixture"]!=true||
                v["split"]!="validation"||r.config["validation"]!=v["rows_sha256"]{return Err(err(ErrorCode::ForbiddenScope,"only audited synthetic CPU data and model are eligible"));}
            // Use the signed, completed training assignment for the expert layout and conservative memory demand.
            let signed:String=tx.query_row("SELECT manifest FROM leases WHERE run=? AND state='committed' AND round=? ORDER BY slot LIMIT 1",
                params![run,r.config["round"].as_u64()],|q|q.get(0)).map_err(sql_error)?;
            let envelope:Value=decode(&signed)?;let m=&envelope["manifest"];
            let rows=safe(&v["rows_sha256"])?;let checkpoint=safe(&pin["checkpoint"])?;let context=safe(&v["max_length"])?;
            let binding=json!({"evaluation_mode":"paired","scope":"local-tiny-cpu","checkpoint_sha256":checkpoint,"expert_id":r.expert,
                "expert_version":pin["version"],"dataset_manifest_sha256":r.spec.dataset_sha256,"rows_sha256":rows,
                "context":context,"model_sha256":model,"adapter_schema":{"sha256":r.spec.schema_sha256},"backend":"torch-cpu-test"});
            Ok((Sample{binding,expert:m["spec"].clone(),rows,checkpoint,model,context,ram:safe(&m["requirements"]["ram"])?,
                validation_tokens:safe(&v["supervised_tokens"])?,stored_file:r.config["weight"]["stream"]==true},signed))
        }).await?;
        let key = PublicIdentity::from_spki_b64(&self.identity.public)?;
        let proof = verify_envelope(input.1.as_bytes(), &key)?;
        if proof.kind() != &EnvelopeKind::Manifest {
            return Err(invalid());
        }
        let manifest: Value =
            serde_json::from_slice(proof.canonical_payload()).map_err(|_| invalid())?;
        let sample = input.0;
        if manifest["run"] != id
            || manifest["backend"] != "torch-cpu-test"
            || manifest["model_sha256"] != json!(sample.model)
            || manifest["expert"] != sample.binding["expert_id"]
            || manifest["schema"] != sample.binding["adapter_schema"]["sha256"]
        {
            return Err(invalid());
        }
        let cas = self.store.fusion_cas()?.resolve().await?;
        let weight = if sample.stored_file {
            self.store.fusion_weights()?.resolve().await?
        } else {
            self.store.fusion_cas()?.resolve().await?
        };
        let binding = sample.binding.clone();
        let result = tokio::task::spawn_blocking(move || measure(&config, &sample, &cas, &weight))
            .await
            .map_err(|_| err(ErrorCode::Unavailable, "local CPU Validation interrupted"))??;
        let record =
            json!({"format":"kvalah-local-cpu-validation/1","binding":binding,"result":result});
        let attestation = json!({"record":record,"signature":self.identity.sign(&record)?});
        let evidence_id = format!("local-cpu-{}", sha256(&canonical(&attestation)?));
        // Verify the local attestation again and pin its bytes with the gate decision.
        let verified = verify_envelope(&canonical(&attestation)?, &key)?;
        let record: Value =
            serde_json::from_slice(verified.canonical_payload()).map_err(|_| invalid())?;
        let embedded = attestation.clone();
        let mut finished = self
            .apply_fusion_validation(id.clone(), evidence_id, move |_| {
                let mut result = record["result"].clone();
                result["local_cpu_attestation"] = embedded;
                Ok((record["binding"].clone(), result))
            })
            .await?;
        drop(_exclusive);
        if finished["status"] == "VALIDATED"
            && let Some(next) = self.continue_training_if_ready(&id).await?
        {
            finished = next;
        }
        Ok(json!({"round":finished,"attestation":attestation,"public_key":self.identity.public}))
    }
}

fn measure(c: &CpuValidatorConfig, s: &Sample, cas: &ReadCas, weights: &ReadCas) -> Result<Value> {
    let scratch = tempfile::tempdir().map_err(io)?;
    let dir = scratch.path().join("validation");
    fs::create_dir(&dir).map_err(io)?;
    let mut rows = Vec::new();
    cas.open_digest(s.rows, 16 * MIB)?
        .read_to_end(&mut rows)
        .map_err(io)?;
    let shard: Value = serde_json::from_slice(&rows).map_err(|_| invalid())?;
    let count = shard["rows"]
        .as_array()
        .filter(|r| !r.is_empty() && r.len() <= 4096)
        .ok_or_else(invalid)?
        .len() as u64;
    if shard["split"] != "validation" {
        return Err(invalid());
    }
    fs::write(dir.join("rows.json"), rows).map_err(io)?;
    let mut src = weights.open_digest(s.checkpoint, 16 * MIB)?;
    copy(
        &mut src,
        &mut File::create_new(dir.join("base.safetensors")).map_err(io)?,
    )
    .map_err(io)?;
    let mut config = Config::new(c.python.clone(), c.python_root.clone());
    config.test_backend = true;
    config.test_worker_dir = Some(scratch.path().to_path_buf());
    config.test_unix_guard = c.unix_guard.clone();
    config.fusion_model_dir = Some(c.model_dir.clone());
    config.threads = 1;
    let supervisor = Supervisor::spawn(config).map_err(map_python)?;
    let outcome = evaluate(c, s, &dir, &supervisor, count);
    supervisor
        .shutdown(Duration::from_secs(2))
        .map_err(map_python)?;
    outcome
}

fn evaluate(
    c: &CpuValidatorConfig,
    s: &Sample,
    dir: &Path,
    python: &Supervisor,
    rows: u64,
) -> Result<Value> {
    let started = Instant::now();
    let clock = system_clock();
    let moment = || {
        let now = clock();
        Moment {
            wall_ms: now,
            monotonic_ms: started.elapsed().as_millis() as u64,
            day: (now / 86_400_000) as u32,
            minute: ((now / 60_000) % 1440) as u16,
        }
    };
    let mut governor = Governor::new(c.policy.clone(), Ledger::default())?;
    governor.set_sensors(c.sensors.clone());
    governor.enable_locally(c.consent);
    if !governor.decide(moment(), Phase::Preflight, false, None).run {
        return Err(err(ErrorCode::Paused, "local preflight denied by Governor"));
    }
    let probe = python
        .call(
            "probe",
            json!({"backend":"torch-cpu-test"}),
            Duration::from_secs(40),
        )
        .map_err(map_python)?;
    let observed = identity::checked_probe(
        &probe,
        c.python.to_str().unwrap_or(""),
        "torch-cpu-test",
        &c.app_version,
    )
    .filter(|_| {
        identity::hash_package(&c.python_root.join("kvalah_compute"))
            .is_ok_and(|digest| probe["package_sha256"] == digest)
    })
    .ok_or_else(|| {
        err(
            ErrorCode::RuntimeMismatch,
            "local CPU Sidecar identity changed",
        )
    })?;
    if python.verify_fusion_model().map_err(map_python)?["files_digest"] != json!(s.model) {
        return Err(err(
            ErrorCode::ModelUnverified,
            "local CPU model differs from Validation pin",
        ));
    }
    let at = moment();
    let backend = Backend::TorchCpuTest;
    let fingerprint = safe(&observed["fingerprint"])?;
    let requirement = Requirement {
        workload: Workload::Evaluation,
        backend: backend.clone(),
        runtime: Some(fingerprint),
        model: Some(s.model),
        context: s.context,
        ram_bytes: s.ram,
        vram_bytes: 0,
        disk_bytes: 0,
        traffic_bytes: 0,
        calibration: None,
    };
    let device = DeviceSnapshot {
        approved: true,
        drained: false,
        consent: c.consent,
        allowed_workloads: vec![Workload::Evaluation],
        heartbeat_at: Some(at.wall_ms),
        transport_age_ms: Some(0),
        backend: Some(backend),
        runtime: Some(fingerprint),
        runtime_observed_at: Some(at.wall_ms),
        model: Some(s.model),
        calibration_key: None,
        preflight_ok: true,
        preflight_context: Some(s.context),
        ram_sample_age_ms: c
            .sensors
            .ram_observed_at
            .and_then(|t| at.wall_ms.checked_sub(t)),
        gpu_sample_age_ms: None,
        ram_available: c.sensors.ram_available_bytes,
        ram_reserve: Some((c.policy.min_free_ram_gib * (1u64 << 30) as f64).ceil() as u64),
        vram_free: None,
        vram_reserve: None,
        worker_limit: c
            .policy
            .max_worker_mem_gib
            .map(|n| (n * (1u64 << 30) as f64) as u64),
        memory_pressure: c.sensors.memory_pressure.unwrap_or(MemoryPressure::Unknown),
        temperature_c: c.sensors.temperature_c,
        temperature_limit_c: Some(c.policy.temp_limit_c),
        disk_available: Some(0),
        traffic_remaining: Some(0),
        cpu_budget_pct: Some(c.policy.cpu_target_pct),
        gpu_duty_pct: Some(c.policy.gpu_target_pct),
        governor_allowed: true,
        busy: false,
    };
    let deadline = at.monotonic_ms + 60_000;
    let permit = governor.reserve(
        PermitRequest {
            resource: "local-validator-cpu",
            job: "paired-validation",
            requirement: &requirement,
            device: &device,
            deadline_ms: deadline,
        },
        at,
    )?;
    let args = json!({"expert":s.expert,"model_files_digest":s.model,"checkpoint_sha256":s.checkpoint,"rows_sha256":s.rows,"max_length":s.context});
    let mut request = python
        .begin_fusion_validation(dir, args, rows)
        .map_err(map_python)?;
    let mut expected = 0u64;
    let evaluated = loop {
        let at = moment();
        if at.monotonic_ms >= deadline
            || !governor.active(&permit, at)
            || c.sensors
                .ram_observed_at
                .and_then(|t| at.wall_ms.checked_sub(t))
                .is_none_or(|age| age > 30_000)
        {
            request.cancel();
            return Err(err(
                ErrorCode::Paused,
                "local Validation resource permit expired",
            ));
        }
        let reply = request.try_reply();
        for e in python
            .take_events()
            .into_iter()
            .filter(|e| e["id"] == request.id && e["type"] == "permit_request")
        {
            if e["step"] != expected
                || !governor
                    .decide(
                        at,
                        if expected == 0 {
                            Phase::Preflight
                        } else {
                            Phase::Compute
                        },
                        false,
                        None,
                    )
                    .run
            {
                request.cancel();
                return Err(err(ErrorCode::Paused, "local Validation boundary denied"));
            }
            request.permit_step(expected).map_err(map_python)?;
            expected += 1;
        }
        if let Some(reply) = reply {
            break reply.map_err(map_python)?;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if expected != 1 + 2 * rows {
        return Err(err(
            ErrorCode::TokenMismatch,
            "incomplete paired Validation",
        ));
    }
    let mut passes = Vec::new();
    for name in ["candidate", "control"] {
        let p = &evaluated[name];
        if p["tokens"] != s.validation_tokens
            || p["nll_sum"]
                .as_f64()
                .is_none_or(|v| !v.is_finite() || v <= 0.)
        {
            return Err(invalid());
        }
        passes.push(json!({"mode":if name=="control"{"bare"}else{name},"rows":rows,"supervised_tokens":p["tokens"],"sum_nll":p["nll_sum"],"correct_tokens":p["correct"]}));
    }
    Ok(
        json!({"passes":passes,"runtime":observed,"elapsed_ms":started.elapsed().as_secs_f64()*1000.}),
    )
}
