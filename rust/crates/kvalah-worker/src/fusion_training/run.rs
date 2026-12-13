use super::*;
use crate::execution::TrainingDemand;
use kvalah_governor::{Moment, ResourcePermit};
use kvalah_protocol::dto::Backend;
use kvalah_python::{Request, Supervisor};
use kvalah_scheduler::MemoryPressure;
use kvalah_storage::OutboxEntry;
use kvalah_transport::{CancellationToken, Diagnostic};
use std::{
    path::Path,
    time::{Duration, Instant},
};

const METRICS: &[&str] = &[
    "compute_ms",
    "model_load_ms",
    "peak_allocated_bytes",
    "peak_reserved_bytes",
    "mlx_peak_bytes",
    "physical_footprint_bytes",
    "grad_norm_before_clip",
    "grad_norm_after_clip",
    "optimizer_state_bytes",
];
fn measured(v: &Value) -> Value {
    let mut out = json!({});
    for &k in METRICS {
        if v[k].as_f64().is_some_and(|v| v.is_finite() && v >= 0.) {
            out[k] = v[k].clone();
        }
    }
    out
}

pub(super) struct Progress {
    pub(super) signing_lease: Option<Value>,
    started: Instant,
    expires: Instant,
    stop: CancellationToken,
    control: Value,
    pub(super) events: Vec<Value>,
    pub(super) governor: Vec<Value>,
    reason: Option<String>,
    total: u64,
    reported: usize,
}

impl Progress {
    fn new(job: &Assignment, now: u64, stop: CancellationToken) -> Result<Self> {
        let expires: u64 = field(&job.value["expires"])?;
        let started = Instant::now();
        Ok(Self {
            signing_lease: None,
            started,
            expires: started + Duration::from_millis(expires.saturating_sub(now).min(1_350_000)),
            stop,
            control: Value::Null,
            events: vec![],
            governor: vec![],
            reason: None,
            total: 0,
            reported: 0,
        })
    }
    fn remaining(&self, w: &Worker, job: &Assignment) -> Result<u64> {
        if self.stop.is_cancelled() {
            return Err(failure(ErrorCode::Stopped, "managed consent withdrawn"));
        }
        let ms = self
            .expires
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        let left = ms.min(job.deadline.saturating_sub(w.remote.now()));
        if left == 0 {
            return Err(failure(ErrorCode::LeaseExpired, "managed permit expired"));
        }
        Ok(left)
    }
    fn observe(&mut self, reason: Option<String>) {
        if self.reason == reason {
            return;
        }
        if self.governor.len() < 128 {
            self.governor.push(json!({"kind":if reason.is_some(){"paused"}else{"resumed"},
                "reason":reason.as_ref().or(self.reason.as_ref()),"at_ms":self.started.elapsed().as_secs_f64()*1000.}));
        }
        self.reason = reason;
    }
}

fn check_encoding(job: &Value, shard: &Value) -> Result<()> {
    match (
        job.get("tokenizer_contract_sha256"),
        shard.get("tokenizer_contract_sha256"),
    ) {
        (None, None) if job["backend"] == BACKEND => Ok(()),
        (Some(a), Some(b)) if a == b && field::<Sha256Digest>(a).is_ok() => Ok(()),
        _ => Err(failure(
            ErrorCode::TokenMismatch,
            "Train encoding does not match assignment",
        )),
    }
}
#[test]
fn unversioned_is_cpu_legacy_only() {
    let mut job = json!({"backend":BACKEND});
    let h = json!({"tokenizer_contract_sha256":"a".repeat(64)});
    assert!(check_encoding(&job, &json!({})).is_ok());
    assert!(check_encoding(&job, &h).is_err());
    job["backend"] = json!("cuda");
    assert!(check_encoding(&job, &json!({})).is_err());
    job["tokenizer_contract_sha256"] = h["tokenizer_contract_sha256"].clone();
    assert!(check_encoding(&job, &h).is_ok());
    assert!(check_encoding(&job, &json!({"tokenizer_contract_sha256":"b".repeat(64)})).is_err());
    assert!(check_encoding(&job, &json!({})).is_err());
}
fn row_budgets(job: &Assignment, data: &[u8]) -> Result<Vec<u64>> {
    let v: Value = serde_json::from_slice(data).map_err(|_| invalid())?;
    check_encoding(&job.value, &v)?;
    let rows = v["rows"].as_array().ok_or_else(invalid)?;
    let accum: usize = field(&job.value["training"]["grad_accum"])?;
    if v["split"] != "train"
        || !(1..=128).contains(&accum)
        || rows.len() != accum * job.steps as usize
    {
        return Err(invalid());
    }
    let mut budgets = Vec::new();
    for group in rows.chunks_exact(accum) {
        let mut count = 0u64;
        for row in group {
            let ids = row["input_ids"].as_array().ok_or_else(invalid)?;
            let mask = row["target_mask"].as_array().ok_or_else(invalid)?;
            if ids.len() != mask.len()
                || !(2..=usize::from(job.context)).contains(&ids.len())
                || ids
                    .iter()
                    .any(|n| n.as_u64().is_none_or(|id| id > u64::from(u32::MAX)))
            {
                return Err(invalid());
            }
            for (i, m) in mask.iter().enumerate() {
                let bit = m
                    .as_u64()
                    .or_else(|| m.as_bool().map(u64::from))
                    .filter(|b| *b <= 1)
                    .ok_or_else(invalid)?;
                if i == 0 && bit != 0 {
                    return Err(invalid());
                }
                count += bit;
            }
        }
        if count == 0 {
            return Err(invalid());
        }
        budgets.push(count);
    }
    if budgets.iter().sum::<u64>() != job.tokens {
        return Err(failure(
            ErrorCode::TokenMismatch,
            "Train masks differ from assignment",
        ));
    }
    Ok(budgets)
}

fn download_renew_backoff(error: &crate::WorkerError, transient: u32) -> Option<Duration> {
    let crate::WorkerError::Transport(error) = error else {
        return None;
    };
    let retryable = match error.code.as_str() {
        "RATE_LIMITED" => {
            error.category == Diagnostic::RateLimited || error.category == Diagnostic::QueueFull
        }
        "UNAVAILABLE" => matches!(
            error.category,
            Diagnostic::ConnectTimeout
                | Diagnostic::DnsError
                | Diagnostic::ConnectionReset
                | Diagnostic::ResponseTimeout
                | Diagnostic::Unavailable
        ),
        _ => false,
    };
    retryable.then(|| {
        let backoff = Duration::from_millis(250 << transient.min(3));
        backoff.max(error.retry_after.unwrap_or_default())
    })
}

fn renew_training_resources(
    state: &mut State,
    permit: &ResourcePermit,
    at: Moment,
    remaining: u64,
) -> Result<()> {
    if state.sensors.memory_pressure == Some(MemoryPressure::Critical)
        || !state
            .governor
            .renew_resources(permit, at, at.monotonic_ms + remaining.min(120_000))
    {
        return Err(failure(ErrorCode::Paused, "managed resources withdrawn"));
    }
    Ok(())
}

impl Worker {
    async fn refresh_fusion(
        &self,
        job: &Assignment,
        p: &mut Progress,
        phase: &str,
        at_boundary: bool,
        local_ready: bool,
    ) -> Result<()> {
        self.training_allowed()?;
        p.remaining(self, job)?;
        let mut body = json!({"phase":phase,"step":p.events.len()});
        if at_boundary && p.events.len() as u64 == job.steps {
            body["signing_lease"] = json!(true);
        }
        if at_boundary {
            let state = match p.control["state"].as_str() {
                Some("PAUSE_REQUESTED") => Some("PAUSED"),
                Some("RESUME_REQUESTED") if local_ready => Some("RUNNING"),
                _ => None,
            };
            if let Some(state) = state {
                body["boundary"] = json!({"revision":p.control["revision"],"state":state});
            }
        }
        let sent = &p.events[p.reported..p.events.len().min(p.reported + 32)];
        if !sent.is_empty() {
            body["step_events"] = json!(sent);
        }
        let start = Instant::now();
        let reply = self.remote.post(&job.url("renew"), body, &p.stop).await?;
        let expires: u64 = field(&reply["expires"])?;
        if expires > job.deadline || expires <= self.remote.now() {
            return Err(failure(
                ErrorCode::LeaseExpired,
                "invalid managed lease renewal",
            ));
        }
        if let Some(renewed) = reply.get("signing_lease").filter(|v| !v.is_null()) {
            let proof = verify_envelope(&bytes(renewed)?, &job.authority)?;
            let fresh: Value =
                serde_json::from_slice(proof.canonical_payload()).map_err(|_| invalid())?;
            let mut expected = job.value.clone();
            expected["expires"] = json!(expires);
            if proof.kind() != &EnvelopeKind::Manifest || fresh != expected {
                return Err(failure(
                    ErrorCode::ForbiddenScope,
                    "renewed receipt authority changes the assignment",
                ));
            }
            p.signing_lease = Some(renewed.clone());
        }
        if !sent.is_empty() {
            let expected: Vec<_> = sent.iter().map(|e| &e["step"]).collect();
            if reply["step_ack"] != json!(expected) {
                return Err(failure(
                    ErrorCode::Unavailable,
                    "unconfirmed step telemetry",
                ));
            }
            p.reported += sent.len();
        }
        p.expires = Instant::now()
            + Duration::from_millis(expires.saturating_sub(self.remote.now()).min(1_350_000));
        match reply["control"]["state"].as_str() {
            Some("CANCELLED" | "RESTART_REQUIRED") => {
                return Err(failure(
                    ErrorCode::Stopped,
                    "managed assignment closed by Coordinator",
                ));
            }
            Some("RUNNING" | "RESUME_REQUESTED" | "PAUSED" | "PAUSE_REQUESTED") => {
                p.control = reply["control"].clone()
            }
            _ => return Err(invalid()),
        }
        let mut s = self.state.lock().unwrap();
        s.snapshot.renew_phases[usize::from(phase == "TRAINING")] += 1;
        crate::sample_latency(&mut s.snapshot.renew_rtt_ms, start);
        Ok(())
    }

    pub(super) async fn prepare_fusion(
        &self,
        lane: &Lane,
        job: &Assignment,
        stop: &CancellationToken,
    ) -> Result<Option<OutboxEntry>> {
        let mut p = Progress::new(job, self.remote.now(), stop.clone())?;
        self.renew_downloading(job, &mut p, false, stop).await?;
        let req = &job.value["requirements"];
        let ram: u64 = field(&req["ram"])?;
        // Node omits result_bytes for full-tensor rounds. All trainable tensors
        // are included in the signed parent, and the Node upload protocol reserves
        // one additional MiB for the safetensors header.
        let tensor_bytes = match job.value.get("result_bytes").filter(|v| !v.is_null()) {
            Some(n) => field::<u64>(n)?,
            None => job.expert.bytes,
        };
        let output = tensor_bytes.checked_add(1 << 20).ok_or_else(invalid)?;
        let native = lane.model.native.as_ref();
        if (native.is_none() && req["vram"] != 0)
            || ram == 0
            || output == 0
            || output > ARTIFACT_LIMIT
        {
            return Err(invalid());
        }
        let disk = job.expert.bytes + job.train.bytes + output.saturating_mul(2);
        self.allow_transfer(disk)?;
        let mut demand = TrainingDemand {
            job: job.id.as_str(),
            backend: native.map_or(Backend::TorchCpuTest, |n| n.backend.clone()),
            model: Some(lane.model.files_digest),
            context: job.context,
            ram,
            disk,
            traffic: disk,
            remaining_ms: p.remaining(self, job)?,
        };
        // Network staging uses the same authority but no compute slot.
        let prefetched = if let Some(n) = native {
            self.training_allowed()?;
            n.validate_job(&job.value)?;
            let (need_ram, need_vram) = n.required(ram, field(&req["vram"])?)?;
            self.fresh_training_sample(n)?
                .admit(&self.config.policy, need_ram, need_vram)?;
            demand.ram = need_ram;
            let staging = self.staging_memory_permit(TrainingDemand {
                job: job.id.as_str(),
                backend: Backend::Mock,
                model: None,
                context: 0,
                ram: disk,
                disk,
                traffic: disk,
                remaining_ms: p.remaining(self, job)?,
            })?;
            let fetched = self.download_fusion(job, &staging, &mut p).await;
            self.state
                .lock()
                .unwrap()
                .governor
                .release_quiesced(&staging);
            Some(fetched?)
        } else {
            None
        };
        let permit = if let Some(n) = native {
            self.training_allowed()?;
            n.validate_job(&job.value)?;
            demand.remaining_ms = p.remaining(self, job)?;
            let (_, need_vram) = n.required(ram, field(&req["vram"])?)?;
            self.native_training_permit(demand, need_vram)?
        } else {
            self.training_permit(demand)?
        };
        let outcome = async {
            let (base, train) = if let Some(files) = prefetched {
                files
            } else {
                self.download_fusion(job, &permit, &mut p).await?
            };
            let budgets = row_budgets(job, &train)?;
            let dir = self.store.prepare_files(job.id.as_str(), &base, &train)?;
            self.retire_artifact(&job.expert, "training-checkpoint", ARTIFACT_LIMIT)
                .await;
            self.retire_artifact(&job.train, "training-rows", ARTIFACT_LIMIT)
                .await;
            let download_ms = p.started.elapsed().as_secs_f64() * 1000.;
            {
                let mut s = self.state.lock().unwrap();
                renew_training_resources(&mut s, &permit, self.moment(), p.remaining(self, job)?)?;
                s.snapshot.artifact_bytes += job.expert.bytes + job.train.bytes;
                s.snapshot.artifact_ms += download_ms;
            }
            let python = self.supervisor().await?;
            let result = self
                .run_fusion_process(&python, job, &dir, &permit, &mut p, &budgets)
                .await;
            let cleanup = self.finish_python(python).await;
            if cleanup.is_err() {
                self.stop();
            }
            cleanup?;
            let result = result?;
            let mut metrics = measured(&result);
            metrics["download_ms"] = json!(download_ms);
            metrics["compute_ms"] = json!(
                p.events
                    .iter()
                    .filter_map(|s| s["compute_ms"].as_f64())
                    .sum::<f64>()
            );
            metrics["wall_ms"] = json!(p.started.elapsed().as_secs_f64() * 1000.);
            let update = self.store.result(&dir)?;
            self.stage_fusion(job, &result, &p, &metrics, &update)
        }
        .await;
        if self.state.lock().unwrap().snapshot.python_pid.is_none() {
            self.state
                .lock()
                .unwrap()
                .governor
                .release_quiesced(&permit);
        }
        outcome
    }

    async fn renew_downloading(
        &self,
        job: &Assignment,
        progress: &mut Progress,
        at_boundary: bool,
        stop: &kvalah_transport::CancellationToken,
    ) -> Result<()> {
        let mut failures = 0_u32;
        loop {
            let remaining = Duration::from_millis(progress.remaining(self, job)?);
            let renewed = tokio::select! {
                biased;
                _ = stop.cancelled() => return Err(failure(ErrorCode::Stopped, "Training download cancelled")),
                renewed = tokio::time::timeout(
                    remaining, self.refresh_fusion(job, progress, "DOWNLOADING", at_boundary, false),
                ) => renewed.map_err(|_| failure(ErrorCode::LeaseExpired, "Training download renewal timed out"))?,
            };
            match renewed {
                Ok(()) => return Ok(()),
                Err(error) => {
                    let Some(delay) = download_renew_backoff(&error, failures) else {
                        return Err(error);
                    };
                    failures = failures.saturating_add(1);
                    self.state.lock().unwrap().snapshot.download_renew_retries += 1;
                    let remaining = Duration::from_millis(progress.remaining(self, job)?);
                    tokio::select! {
                        biased;
                        _ = stop.cancelled() => return Err(failure(ErrorCode::Stopped, "Training download cancelled")),
                        _ = tokio::time::sleep(delay.min(remaining)) => {}
                    }
                }
            }
        }
    }

    async fn download_fusion(
        &self,
        job: &Assignment,
        permit: &ResourcePermit,
        progress: &mut Progress,
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        let stop = progress.stop.child_token();
        let expires = std::sync::Mutex::new(progress.expires);
        let remaining = || {
            let time = expires
                .lock()
                .unwrap()
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(
                    job.deadline.saturating_sub(self.remote.now()),
                ));
            if time.is_zero() {
                return Err(failure(
                    ErrorCode::LeaseExpired,
                    "Training download lease expired",
                ));
            }
            Ok(time)
        };
        let download = async {
            let base = self
                .fusion_bytes(job, &job.expert, "training-checkpoint", &stop, remaining)
                .await?;
            let rows = self
                .fusion_bytes(job, &job.train, "training-rows", &stop, remaining)
                .await?;
            Ok((base, rows))
        };
        let renew = async {
            loop {
                tokio::time::sleep(Duration::from_secs(2).min(remaining()?)).await;
                self.renew_downloading(job, progress, true, &stop).await?;
                if progress.control["state"] == "PAUSED" {
                    return Err(failure(
                        ErrorCode::Paused,
                        "Coordinator paused the artifact transfer",
                    ));
                }
                let remaining = progress.remaining(self, job)?;
                renew_training_resources(
                    &mut self.state.lock().unwrap(),
                    permit,
                    self.moment(),
                    remaining,
                )?;
                *expires.lock().unwrap() = progress.expires;
            }
        };
        let result = tokio::select! {
            biased;
            _ = stop.cancelled() => Err(failure(ErrorCode::Stopped, "Training download cancelled")),
            result = renew => result,
            result = download => result,
        };
        stop.cancel();
        result
    }

    async fn run_fusion_process(
        &self,
        python: &Supervisor,
        job: &Assignment,
        dir: &Path,
        permit: &ResourcePermit,
        p: &mut Progress,
        budgets: &[u64],
    ) -> Result<Value> {
        let actual = self.checked_probe(python, &p.stop).await?;
        if job.value["runtime_evidence"] != actual.evidence {
            return Err(failure(
                ErrorCode::RuntimeMismatch,
                "assigned and loaded runtimes differ",
            ));
        }
        let mut args = json!({"expert":job.value["spec"],"model_files_digest":job.value["model_sha256"],"checkpoint_sha256":job.expert.sha256,
            "rows_sha256":job.train.sha256,"max_length":job.context,"training":job.value["training"],"expected_supervised_tokens":job.tokens});
        if !job.value["parameter_mask"].is_null() {
            args["parameter_mask"] = job.value["parameter_mask"].clone();
        }
        p.remaining(self, job)?;
        let mut request = python.begin_fusion_train(dir, args)?;
        self.state.lock().unwrap().snapshot.training_invocations += 1;
        match self
            .fusion_steps(python, &mut request, job, permit, p, budgets)
            .await
        {
            Ok(mut result) => {
                result["loaded_runtime"] = actual.evidence;
                Ok(result)
            }
            Err(error) => {
                let _ = tokio::task::spawn_blocking(move || request.cancel()).await;
                Err(error)
            }
        }
    }

    async fn fusion_steps(
        &self,
        python: &Supervisor,
        request: &mut Request,
        job: &Assignment,
        permit: &ResourcePermit,
        p: &mut Progress,
        budgets: &[u64],
    ) -> Result<Value> {
        let mut waiting = None;
        let mut next_poll = Instant::now();
        let mut step_started = self.moment().monotonic_ms;
        let gpu = job.value["backend"] != BACKEND;
        let mut loaded = false;
        let mut next_permit = Instant::now();
        loop {
            let reply = request.try_reply();
            for e in python
                .take_events()
                .into_iter()
                .filter(|e| e["id"] == request.id)
            {
                match e["type"].as_str() {
                    Some("permit_request") => {
                        waiting = Some(field::<u64>(&e["step"])?);
                        next_poll = Instant::now();
                    }
                    Some("loaded") if gpu => {
                        if loaded
                            || e["resident_bytes"].as_u64().unwrap_or(0) == 0
                            || e["cache_hit"] != false
                        {
                            return Err(invalid());
                        }
                        loaded = true;
                        let at = self.moment();
                        let wall = at.monotonic_ms.saturating_sub(step_started);
                        let ledger = {
                            let mut s = self.state.lock().unwrap();
                            // Charge all placement wall time, including lazy initialization.
                            s.governor.account(at, wall, wall, 0, 0, None);
                            let delay = s.governor.after_step(wall, step_started, at)?;
                            if !delay.is_finite() {
                                return Err(failure(ErrorCode::Paused, "training paused"));
                            }
                            next_permit =
                                Instant::now() + Duration::from_millis(delay.ceil() as u64);
                            s.governor.ledger().clone()
                        };
                        self.store.save_ledger(&ledger)?;
                    }
                    Some("step") => {
                        if gpu
                            && (!loaded
                                || ["grad_norm_before_clip", "grad_norm_after_clip"]
                                    .iter()
                                    .any(|k| {
                                        e[*k].as_f64().is_none_or(|v| !v.is_finite() || v < 0.)
                                    }))
                        {
                            return Err(invalid());
                        }
                        let i = p.events.len();
                        let count = *budgets.get(i).ok_or_else(invalid)?;
                        if e["step"] != i + 1
                            || e["supervised_tokens"] != count
                            || e["supervised_tokens_total"] != p.total + count
                            || e["loss"].as_f64().is_none_or(|v| !v.is_finite() || v < 0.)
                        {
                            return Err(failure(
                                ErrorCode::TokenMismatch,
                                "Sidecar observation differs from Train mask",
                            ));
                        }
                        let mut obs = measured(&e);
                        for k in ["step", "supervised_tokens", "loss"] {
                            obs[k] = e[k].clone();
                        }
                        let compute = obs["compute_ms"].as_f64().ok_or_else(invalid)? as u64;
                        self.store
                            .training_step(&job.id, i as u64 + 1, &canonical(&obs)?)?;
                        p.events.push(obs);
                        p.total += count;
                        let at = self.moment();
                        let wall = at.monotonic_ms.saturating_sub(step_started);
                        let ledger = {
                            let mut s = self.state.lock().unwrap();
                            s.governor.account(
                                at,
                                wall,
                                if gpu { wall } else { 0 },
                                e["cpu_ms"].as_f64().unwrap_or_default() as u64,
                                0,
                                None,
                            );
                            let delay = s.governor.after_step(
                                if gpu { wall } else { compute.min(wall) },
                                step_started,
                                at,
                            )?;
                            if gpu {
                                if !delay.is_finite() {
                                    return Err(failure(ErrorCode::Paused, "training paused"));
                                }
                                next_permit =
                                    Instant::now() + Duration::from_millis(delay.ceil() as u64);
                            }
                            s.snapshot.optimizer_steps += 1;
                            s.governor.ledger().clone()
                        };
                        self.store.save_ledger(&ledger)?;
                    }
                    _ => (),
                }
            }
            if let Some(reply) = reply {
                let reply = reply?;
                if gpu && !loaded {
                    return Err(invalid());
                }
                return Ok(reply);
            }
            let remaining = p.remaining(self, job)?;
            let local = || -> Result<Option<String>> {
                let mut s = self.state.lock().unwrap();
                let at = self.moment();
                renew_training_resources(&mut s, permit, at, remaining)?;
                let phase = if waiting == Some(0) {
                    Phase::Preflight
                } else {
                    Phase::Compute
                };
                let d = s.governor.decide(at, phase, false, None);
                Ok(if !d.run || !s.governor.resource_active(permit, at) {
                    Some(format!("{:?}", d.reason))
                } else {
                    None
                })
            };
            if Instant::now() >= next_poll {
                let reason = local()?;
                match self
                    .refresh_fusion(job, p, "TRAINING", waiting.is_some(), reason.is_none())
                    .await
                {
                    Ok(()) => {
                        let reason = if p.control["state"] != "RUNNING" {
                            Some("admin_pause".into())
                        } else {
                            local()?
                        };
                        let allowed = reason.is_none();
                        p.observe(reason);
                        if let Some(step) =
                            waiting.filter(|_| allowed && Instant::now() >= next_permit)
                        {
                            if gpu {
                                let n = self.native_plan().ok_or_else(invalid)?;
                                let s = self.fresh_training_sample(n)?;
                                if step == 0 {
                                    let req = &job.value["requirements"];
                                    let (ram, vram) =
                                        n.required(field(&req["ram"])?, field(&req["vram"])?)?;
                                    s.admit(&self.config.policy, ram, vram)?;
                                } else if !loaded {
                                    return Err(invalid());
                                }
                                self.install_sensors(s.sensors);
                                if let Some(reason) = local()? {
                                    p.observe(Some(reason));
                                    next_poll = Instant::now() + Duration::from_secs(1);
                                    continue;
                                }
                            }
                            p.remaining(self, job)?;
                            self.training_allowed()?;
                            request.permit_step(step)?;
                            waiting = None;
                            step_started = self.moment().monotonic_ms;
                            self.phase("TRAINING", Some(job.id.to_string()));
                        } else if waiting.is_some() {
                            self.phase(
                                if gpu && Instant::now() < next_permit {
                                    "WAITING_FOR_DUTY_CYCLE"
                                } else {
                                    "PAUSED"
                                },
                                Some(job.id.to_string()),
                            );
                        }
                    }
                    Err(e)
                        if matches!(
                            e.code(),
                            "UNAVAILABLE" | "RATE_LIMITED" | "SESSION_REQUIRED"
                        ) =>
                    {
                        p.observe(Some(e.code().into()));
                        self.note_error(&e);
                    }
                    Err(e) => return Err(e),
                }
                next_poll = Instant::now()
                    + Duration::from_millis(if waiting.is_some() {
                        1000
                    } else {
                        (remaining / 3).clamp(250, 8000)
                    });
            }
            let delay = if waiting.is_some() {
                next_poll
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(250))
            } else {
                Duration::from_millis(30)
            };
            tokio::select! {_=p.stop.cancelled()=>{},_=tokio::time::sleep(delay.min(Duration::from_millis(remaining)))=>{}}
        }
    }
}

#[cfg(test)]
mod download_renew_tests {
    use super::*;
    use kvalah_transport::TransportError;

    #[test]
    fn only_transient_renew_failures_wait_for_retry() {
        let unavailable = TransportError::new(Diagnostic::Unavailable, "UNAVAILABLE");
        assert_eq!(
            download_renew_backoff(&unavailable.into(), 9),
            Some(Duration::from_secs(2))
        );
        let mut limited = TransportError::new(Diagnostic::RateLimited, "RATE_LIMITED");
        limited.retry_after = Some(Duration::from_secs(3));
        assert_eq!(
            download_renew_backoff(&limited.into(), 0),
            Some(Duration::from_secs(3))
        );
        for (category, code) in [
            (Diagnostic::Cancelled, "UNAVAILABLE"),
            (Diagnostic::SessionSuperseded, "SESSION_SUPERSEDED"),
            (Diagnostic::Unknown, "NOT_OWNER"),
            (Diagnostic::Unknown, "LEASE_EXPIRED"),
            (Diagnostic::Unknown, "REVOKED"),
            (Diagnostic::InvalidSignature, "BAD_SIGNATURE"),
        ] {
            assert_eq!(
                download_renew_backoff(&TransportError::new(category, code).into(), 0),
                None
            );
        }
    }
}
