use super::{datasets, evaluation::LocalEvaluator, participation::domain, preparation, *};
use kvalah_coordinator::LabVariant;
use kvalah_core::ErrorCode;
use kvalah_fusion::{evaluation::Split, round::MaskToken};
use kvalah_protocol::{
    hash::sha256,
    legacy::test_tensor_specs,
    tensors::{Layout, Tensor, write_tensors},
};
use std::{collections::BTreeSet, sync::Weak};

const SEED: u64 = 20_261_126;
const DEVICES: usize = 3;
const STEPS: usize = 3;
const PER_ROUND: usize = DEVICES * STEPS;
const CONTEXT: usize = 256;

fn initial_adapter() -> ApiResult<Vec<u8>> {
    let specs = test_tensor_specs(true);
    let data = specs
        .iter()
        .map(|spec| {
            let size = spec.shape.iter().product::<u64>() as usize;
            if spec.trainable {
                return vec![0; size * 4];
            }
            let bound = 1.0 / (spec.shape[1] as f64).sqrt();
            (0..size.div_ceil(8))
                .flat_map(|index| {
                    let block = sha256(
                        format!("kvalah-compute-v2|{SEED}|{}|{index}", spec.name).as_bytes(),
                    );
                    std::array::from_fn::<_, 8, _>(|i| {
                        let offset = i * 4;
                        let v = u32::from_le_bytes(
                            block.as_bytes()[offset..offset + 4]
                                .try_into()
                                .expect("SHA-256 word"),
                        );
                        (((2.0 * f64::from(v >> 8) / 16_777_216.0 - 1.0) * bound) as f32)
                            .to_le_bytes()
                    })
                })
                .take(size)
                .flatten()
                .collect::<Vec<u8>>()
        })
        .collect::<Vec<_>>();
    let tensors = specs
        .iter()
        .zip(&data)
        .map(|(spec, bytes)| Tensor {
            name: &spec.name,
            shape: &spec.shape,
            data: bytes,
        })
        .collect::<Vec<_>>();
    let mut bytes = Vec::new();
    write_tensors(
        &mut bytes,
        &tensors,
        Layout::Legacy,
        Some(&vec![
            ("kind".into(), "kvalah-ffa-adapter".into()),
            ("profile".into(), preparation::TEST_PROFILE.into()),
            ("round".into(), "0".into()),
        ]),
        16 << 20,
    )
    .map_err(bridge_error)?;
    Ok(bytes)
}

#[derive(Deserialize)]
struct Start {
    request_id: String,
    device_ids: Vec<DeviceId>,
    #[serde(default)]
    accept_unverified: bool,
}

pub(super) async fn readiness(
    coord: &Coordinator,
    prefs: &Preferences,
    requested: Option<Vec<DeviceId>>,
) -> ApiResult<Value> {
    let catalog = coord.desktop_catalog().await.map_err(bridge_error)?;
    let all: Vec<DeviceId> = catalog["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|device| decode(device["id"].clone()))
        .collect::<ApiResult<_>>()?;
    let parent = initial_adapter()?.len() as u64;
    // Upper bound on canonical JSON for three rows with 256 u32 IDs and binary flags.
    let mut devices = coord
        .desktop_smoke_admission(all, parent, 12 << 10)
        .await
        .map_err(bridge_error)?;
    for d in &mut devices {
        if let Some(known) = catalog["devices"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|known| known["id"] == d["id"])
        {
            d["alias"] = known["alias"].clone();
        }
    }
    let ids = requested.unwrap_or_else(|| {
        devices
            .iter()
            .filter(|d| d["reason"].is_null())
            .filter_map(|d| d["id"].as_str()?.parse().ok())
            .take(DEVICES)
            .collect()
    });
    let admitted = ids.len() == DEVICES
        && ids
            .iter()
            .map(DeviceId::as_str)
            .collect::<BTreeSet<_>>()
            .len()
            == DEVICES
        && ids.iter().all(|id| {
            devices
                .iter()
                .any(|d| d["id"] == id.as_str() && d["reason"].is_null())
        });
    let local = prefs.setup.profile_id == preparation::TEST_PROFILE
        && prefs.setup.verified_preflight()
        && prefs.setup.preflight["max_length"] == CONTEXT
        && !prefs.participation.paused
        && prefs
            .setup
            .runtime
            .as_ref()
            .is_some_and(|r| r.backend == "mock");
    let reason = if !admitted {
        Some("below_quorum")
    } else if !local {
        Some("local_evaluator_required")
    } else {
        None
    };
    Ok(
        json!({"ready":reason.is_none(),"reason":reason,"devices":devices,"ids":ids,"target":DEVICES,"unverified":true}),
    )
}

struct RoundInput<'a> {
    experiment: &'a ExperimentId,
    dataset: &'a str,
    manifest: Sha256Digest,
    parent: Sha256Digest,
    workers: &'a [DeviceId],
    rows: &'a [(String, kvalah_fusion::round::TrainRow)],
}

impl RoundInput<'_> {
    async fn contract(&self, coord: &Coordinator, round: usize) -> ApiResult<RoundContract> {
        if self.rows.len() < PER_ROUND {
            return Err(domain(
                ErrorCode::DatasetInvalid,
                "Smoke requires at least nine independent Train examples",
            ));
        }
        let offset = round * PER_ROUND;
        let stop = offset + PER_ROUND;
        let n = self.rows.len();
        let sampled = (offset / n..=(stop - 1) / n)
            .flat_map(|epoch| {
                let mut permutation = self.rows.iter().enumerate().collect::<Vec<_>>();
                permutation.sort_by_cached_key(|(_, (id, _))| {
                    *sha256(format!("{SEED}|{epoch}|{id}").as_bytes()).as_bytes()
                });
                permutation
                    .into_iter()
                    .map(move |(index, (id, row))| (epoch, index, id, row))
            })
            .skip(offset % n)
            .take(PER_ROUND)
            .collect::<Vec<_>>();
        let mut slots = Vec::with_capacity(DEVICES);
        for (slot, (worker, window)) in self
            .workers
            .iter()
            .zip(sampled.as_chunks::<STEPS>().0)
            .enumerate()
        {
            let mut rows = Vec::with_capacity(STEPS);
            let mut masks = Vec::with_capacity(STEPS);
            let mut row_ids = Vec::with_capacity(STEPS);
            let mut indices = Vec::with_capacity(STEPS);
            let mut tokens = 0;
            for (epoch, index, id, row) in window {
                let mask = row
                    .target_mask
                    .iter()
                    .map(|flag| match flag {
                        MaskToken::Boolean(value) => u8::from(*value),
                        MaskToken::Numeric(value) => *value,
                    })
                    .collect::<Vec<_>>();
                tokens += row.supervised(CONTEXT).map_err(bridge_error)?;
                rows.push(
                    json!({"id":id,"epoch":epoch,"input_ids":row.input_ids,"target_mask":mask}),
                );
                masks.push(mask);
                indices.push(epoch * n + index);
                row_ids.push(id);
            }
            let shard = datasets::canonical(
                &json!({"assignment_kind":"sft_rows","dataset_id":self.dataset,
                "round":round,"slot":slot,"rows":rows}),
            )?;
            let artifact = coord
                .import_artifact(shard, "assignment")
                .await
                .map_err(bridge_error)?;
            slots.push(json!({"slot":slot,"worker":worker,"shard":artifact.sha256,"train_indices":indices,
                "mask_checksum":datasets::digest_json(&json!(masks))?,"row_ids":row_ids,"tokens":tokens,"steps":STEPS}));
        }
        decode(
            json!({"id":self.experiment,"parent":self.parent,"dataset_id":self.dataset,"dataset_sha256":self.manifest,
            "context":CONTEXT,"cursor":{"epoch":offset / n,"index":offset % n},"next_cursor":{"epoch":stop / n,"index":stop % n},
            "quorum":{"mode":"all","min":DEVICES,"target":DEVICES,"min_tokens":0},"slots":slots}),
        )
    }
}

async fn stage(
    app: &App,
    prefs: &Preferences,
    coord: &Coordinator,
    id: ExperimentId,
    initial: bool,
    stop: CancellationToken,
) -> ApiResult<()> {
    let evaluator = LocalEvaluator::configured(app, prefs)?;
    let (checkpoint, bytes) = coord
        .desktop_experiment_checkpoint(id.clone(), initial)
        .await
        .map_err(bridge_error)?;
    let model = prefs.setup.model.as_ref().ok_or_else(invalid)?;
    if checkpoint["config"]["desktop_smoke_model"] != json!(model.files_digest) {
        return Err(domain(
            ErrorCode::CheckpointIncompatible,
            "Restore the model used to create this Smoke experiment",
        ));
    }
    let stage = if initial { "initial" } else { "final" };
    if checkpoint["eval"][stage]["status"] == "DONE" {
        return Ok(());
    }
    let dataset = string(&checkpoint["config"], "dataset_id")?.to_owned();
    let (_, manifest) = coord
        .desktop_dataset(dataset.clone())
        .await
        .map_err(bridge_error)?;
    let selection = coord
        .desktop_dataset_split(dataset, Split::Validation)
        .await
        .map_err(bridge_error)?;
    let adapter = preparation::adapter(preparation::TEST_PROFILE, selection.context as u64);
    let metrics = evaluator.evaluate(adapter, bytes, selection, stop).await?;
    coord
        .desktop_record_smoke_validation(
            id,
            initial,
            digest(&checkpoint, "hash")?,
            manifest,
            metrics,
        )
        .await
        .map_err(bridge_error)?;
    Ok(())
}

pub(super) async fn start(
    app: &App,
    prefs: &Preferences,
    coord: &Coordinator,
    project: &str,
    stop: CancellationToken,
    input: Value,
) -> ApiResult<Value> {
    let request: Start = decode(input)?;
    if !(12..=70).contains(&request.request_id.len())
        || !request
            .request_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || request.device_ids.len() != DEVICES
        || request
            .device_ids
            .iter()
            .map(DeviceId::as_str)
            .collect::<BTreeSet<_>>()
            .len()
            != DEVICES
    {
        return Err(invalid());
    }
    let suffix = sha256(format!("{project}|smoke|{}", request.request_id).as_bytes()).to_string();
    let id: ExperimentId = format!("exp-{}", &suffix[..12])
        .parse()
        .map_err(bridge_error)?;
    let workers = json!(request.device_ids);
    let existing = coord
        .desktop_smoke_status(id.clone(), request.request_id.clone(), workers.clone())
        .await
        .map_err(bridge_error)?;
    if let Some(existing) = &existing
        && existing["state"] != "CREATED"
    {
        return Ok(existing.clone());
    }
    let assert_ready = async || {
        let ready = readiness(coord, prefs, Some(request.device_ids.clone())).await?;
        if ready["ready"] != true {
            return Err(ApiError {
                detail: ready["reason"].as_str().map(str::to_owned),
                ..error(
                    StatusCode::CONFLICT,
                    "SMOKE_BLOCKED",
                    "Network is not ready",
                )
            });
        }
        if !request.accept_unverified {
            return Err(domain(
                ErrorCode::ModelUnverified,
                "Accept engineering-only scope before starting a mock Smoke",
            ));
        }
        Ok(())
    };
    assert_ready().await?;
    if existing.is_none() {
        let model = prefs.setup.model.as_ref().ok_or_else(invalid)?;
        let revision = model.files_digest.to_string()[..12].to_owned();
        let dataset = format!("smoke-sft-v1@{revision}");
        let (manifest, hash) = match coord.desktop_dataset(dataset.clone()).await {
            Ok(found) => found,
            Err(e) if e.code == ErrorCode::DatasetRequired => {
                datasets::import(
                    app,
                    prefs,
                    coord,
                    json!({"fixture":true,"dataset_id":"smoke-sft-v1","revision":revision}),
                )
                .await?;
                coord
                    .desktop_dataset(dataset.clone())
                    .await
                    .map_err(bridge_error)?
            }
            Err(e) => return Err(bridge_error(e)),
        };
        let train_count = manifest["split_counts"]["train"]
            .as_u64()
            .ok_or_else(invalid)? as usize;
        if manifest["synthetic"] != true
            || manifest["profile_id"] != preparation::TEST_PROFILE
            || manifest["max_length"] != CONTEXT
            || !(PER_ROUND..=20_000).contains(&train_count)
            || manifest["split_counts"]["validation"].as_u64().unwrap_or(0) == 0
        {
            return Err(domain(
                ErrorCode::DatasetInvalid,
                "The bundled synthetic Smoke split or context does not match",
            ));
        }
        let rows = coord
            .desktop_dataset_window(dataset.clone(), 0, train_count)
            .await
            .map_err(bridge_error)?;
        let parent = coord
            .import_artifact(initial_adapter()?, "checkpoint")
            .await
            .map_err(bridge_error)?
            .sha256;
        let source = RoundInput {
            experiment: &id,
            dataset: &dataset,
            manifest: hash,
            parent,
            workers: &request.device_ids,
            rows: &rows,
        };
        let first = source
            .contract(coord, 0)
            .await?
            .preview()
            .map_err(bridge_error)?;
        let second = source.contract(coord, 1).await?;
        let config = json!({"protocol_version":"2.0","task_type":"ffa_lora_sft","update_kind":"absolute_b","name":"Smoke",
            "preset":"smoke","profile_id":preparation::TEST_PROFILE,"dataset_id":dataset,"variants":["mock"],
            "seed":SEED,"rounds":2,"local_steps":STEPS,"batch_size":1,"grad_accum":1,"max_length":CONTEXT,
            "optimizer":{"name":"sgd","lr":0.001,"clip_norm":1,"reset":"per_round"},
            "quorum":{"mode":"all","min":DEVICES,"target":DEVICES},"lease_ttl_s":120,"round_deadline_s":600,
            "eval":{"initial":true,"final":true,"every":0},"research_confirmed":false,"reuse_accepted_updates":true,
            "target_device_ids":workers,"desktop_smoke_request":request.request_id,"desktop_smoke_next_round":second,
            "desktop_smoke_model":model.files_digest,"schema_hash":kvalah_protocol::legacy::test_schema_digest().map_err(bridge_error)?});
        coord
            .create_experiment(ExperimentPlan {
                id: id.clone(),
                run_id: format!("smoke-{}", &suffix[12..18]),
                config,
                variant: LabVariant::Mock,
                model_digest: None,
                contract: first.contract().clone(),
                confirmed_digest: first.digest(),
            })
            .await
            .map_err(bridge_error)?;
    }
    stage(app, prefs, coord, id.clone(), true, stop).await?;
    assert_ready().await?;
    coord
        .start_experiment(id.clone())
        .await
        .map_err(bridge_error)?;
    coord
        .desktop_smoke_status(id, request.request_id, workers)
        .await
        .map_err(bridge_error)?
        .ok_or_else(unavailable)
}

pub(super) async fn supervise(
    app: Weak<App>,
    coord: Arc<Coordinator>,
    gate: Arc<Semaphore>,
    stop: CancellationToken,
) {
    let mut wait = Duration::from_secs(1);
    loop {
        tokio::select! { _ = stop.cancelled() => break, _ = tokio::time::sleep(wait) => {} }
        let Ok(Some(id)) = coord.desktop_pending_smoke_validation().await else {
            wait = Duration::from_secs(1);
            continue;
        };
        let Ok(_permit) = gate.try_acquire() else {
            continue;
        };
        let Some(app) = app.upgrade() else {
            break;
        };
        let Ok(prefs) = app
            .compute
            .inner
            .try_lock()
            .map(|state| state.preferences.clone())
        else {
            continue;
        };
        if stage(&app, &prefs, &coord, id, false, stop.child_token())
            .await
            .is_ok()
        {
            wait = Duration::from_secs(1);
        } else {
            wait = (wait * 2).min(Duration::from_secs(30));
        }
    }
}
