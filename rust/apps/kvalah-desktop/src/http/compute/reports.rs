use super::{datasets::read_file, participation::domain, *};
use kvalah_core::ErrorCode;
use kvalah_fusion::aggregation::{self, ComputeProfile, ComputeRound, Source, Update, UpdateOrder};
use kvalah_protocol::{
    hash::sha256,
    tensors::{Layout, verify_file},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Cursor, Read, Write},
    path::Path,
};

const LIMIT: u64 = 320 << 20;

fn source(bytes: &[u8]) -> Source<Cursor<&[u8]>> {
    Source {
        reader: Cursor::new(bytes),
        bytes: bytes.len() as u64,
        sha256: sha256(bytes),
    }
}

fn member(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 200
        && path.split('/').all(|part| {
            !part.is_empty()
                && !matches!(part, "." | "..")
                && !part.contains([':', '\\', '\0', '\r', '\n'])
        })
}

fn read_archive(path: &Path, legacy: bool) -> ApiResult<BTreeMap<String, Vec<u8>>> {
    let input = read_file(path, LIMIT)?;
    let mut archive = zip::ZipArchive::new(Cursor::new(input))
        .map_err(|_| domain(ErrorCode::InvalidSchema, "Invalid ZIP archive"))?;
    if archive.len() > 4096 {
        return Err(domain(ErrorCode::TooLarge, "Too many archive entries"));
    }
    let mut result = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut total = 0;
    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|_| invalid())?;
        let name = entry.name().map_err(|_| invalid())?;
        let name = if legacy {
            name.replace('\\', "/")
        } else {
            name.into_owned()
        };
        let dir = entry.is_dir();
        if !member(name.trim_end_matches('/'))
            || entry.is_symlink()
            || !seen.insert(name.to_ascii_lowercase())
        {
            return Err(invalid());
        }
        if dir {
            continue;
        }
        total += entry.size();
        if total > LIMIT || entry.size() > 64 << 20 {
            return Err(domain(
                ErrorCode::TooLarge,
                "Archive expansion exceeds the allowed size",
            ));
        }
        let length = entry.size();
        let mut data = Vec::with_capacity(length as usize);
        entry
            .take(length + 1)
            .read_to_end(&mut data)
            .map_err(|_| domain(ErrorCode::HashMismatch, "Archive CRC failed"))?;
        if data.len() as u64 != length {
            return Err(domain(
                ErrorCode::HashMismatch,
                "Archive member length differs",
            ));
        }
        result.insert(name, data);
    }
    Ok(result)
}

fn archive_bytes(mut entries: BTreeMap<String, Vec<u8>>) -> ApiResult<(Vec<u8>, usize)> {
    let sums = entries
        .iter()
        .map(|(name, bytes)| format!("{}  {name}\n", sha256(bytes)))
        .collect::<String>();
    entries.insert("SHA256SUMS".into(), sums.into_bytes());
    let count = entries.len();
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, bytes) in entries {
        zip.start_file(name, options).map_err(|_| unavailable())?;
        zip.write_all(&bytes).map_err(|_| unavailable())?;
    }
    Ok((zip.finish().map_err(|_| unavailable())?.into_inner(), count))
}

pub(super) async fn export(coord: &Coordinator, input: Value) -> ApiResult<Value> {
    let id = string(&input, "experiment_id")?
        .parse()
        .map_err(bridge_error)?;
    let dir: PathBuf = decode(input["dir"].clone())?;
    if !dir.is_absolute() {
        return Err(invalid());
    }
    let include = input["include_weights"] == true;
    let report = coord
        .desktop_report(id, include, input["include_aliases"] == true)
        .await
        .map_err(bridge_error)?;
    let experiment: Value =
        serde_json::from_slice(report.get("experiment.json").ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
    let file = format!(
        "kvalah-compute-report-{}.zip",
        string(&experiment, "run_id")?
    );
    tokio::task::spawn_blocking(move||{
        let (bytes,files)=archive_bytes(report)?;
        let folder=Directory::open(&dir).map_err(bridge_error)?;
        if folder.read(&file,LIMIT).map_err(bridge_error)?.as_deref()!=Some(&bytes){folder.create(&file,&bytes).map_err(bridge_error)?;}
        Ok(json!({"path":dir.join(file),"bytes":bytes.len(),"sha256":sha256(&bytes),"files":files,"includes_weights":include}))
    }).await.map_err(|_|unavailable())?
}

fn document(files: &BTreeMap<String, Vec<u8>>, key: &str) -> ApiResult<Value> {
    serde_json::from_slice(
        files
            .get(key)
            .ok_or_else(|| domain(ErrorCode::NotFound, "Required archive member missing"))?,
    )
    .map_err(|_| invalid())
}

fn frozen(bytes: &[u8], profile: ComputeProfile) -> ApiResult<Sha256Digest> {
    verify_file(
        &mut Cursor::new(bytes),
        bytes.len() as u64,
        Layout::Legacy,
        Some(&profile.specs()),
    )
    .map(|check| check.frozen)
    .map_err(bridge_error)
}

pub(super) fn verify(path: &Path) -> ApiResult<Value> {
    let files = read_archive(path, false)?;
    let Some(sums) = files.get("SHA256SUMS") else {
        return Ok(json!({"ok":false,"problems":["SHA256SUMS missing"]}));
    };
    let mut problems = Vec::new();
    let mut named = BTreeSet::new();
    for line in std::str::from_utf8(sums).map_err(|_| invalid())?.lines() {
        let Some((hash, name)) = line.split_once("  ") else {
            return Err(invalid());
        };
        if !member(name) || name == "SHA256SUMS" || !named.insert(name) {
            return Err(invalid());
        }
        if !files
            .get(name)
            .is_some_and(|bytes| sha256(bytes).to_string() == hash)
        {
            problems.push(format!("hash mismatch or missing {name}"));
        }
    }
    if named.len() + 1 != files.len() {
        problems.push("Unlisted ZIP members".into());
    }
    let mut checks = vec![json!({"check":"file hashes","ok":problems.is_empty()})];
    let exp = document(&files, "experiment.json")?;
    let rounds = document(&files, "rounds.json")?;
    let Some(mut committed) = rounds.as_array().map(|r| {
        r.iter()
            .filter(|r| r["state"] == "COMMITTED")
            .collect::<Vec<_>>()
    }) else {
        return Err(invalid());
    };
    committed.sort_by_key(|r| r["idx"].as_u64());
    let mut parent = digest(&exp, "initial_hash")?;
    let source_checkpoint = &exp["config"]["initial_checkpoint"];
    let mut lineage_ok = source_checkpoint.is_null()
        || (source_checkpoint["sha256"] == json!(parent)
            && source_checkpoint["source_round"]
                .as_u64()
                .is_some_and(|value| value > 0)
            && source_checkpoint["row_offset"]
                .as_u64()
                .is_some_and(|value| value > 0)
            && source_checkpoint["experiment_id"].is_string()
            && source_checkpoint["experiment_id"] != exp["id"]);
    for (idx, row) in committed.iter().enumerate() {
        lineage_ok &= row["idx"] == idx && row["parent_hash"] == json!(parent);
        parent = digest(row, "checkpoint_hash")?;
    }
    checks.push(json!({"check":"lineage","ok":lineage_ok}));
    if !lineage_ok {
        problems.push("lineage broken".into());
    }
    let profile = match exp["config"]["profile_id"].as_str() {
        Some(super::preparation::TEST_PROFILE) => ComputeProfile::Smoke,
        Some(super::preparation::OFFICIAL_PROFILE) => ComputeProfile::Ministral3b,
        _ => return Err(invalid()),
    };
    let weights = |hash: Sha256Digest| {
        files
            .get(&format!("weights/{hash}.safetensors"))
            .map(Vec::as_slice)
    };
    let initial = digest(&exp, "initial_hash")?;
    if let Some(bytes) = weights(initial) {
        let a = digest(&exp, "frozen_a_hash")?;
        let mut stable =
            sha256(bytes) == initial && frozen(bytes, profile).is_ok_and(|actual| actual == a);
        let mut exact = true;
        for row in &committed {
            let parent = digest(row, "parent_hash")?;
            let child = digest(row, "checkpoint_hash")?;
            let (Some(base), Some(next)) = (weights(parent), weights(child)) else {
                exact = false;
                break;
            };
            let mut observed = Vec::new();
            let updates = row["accepted"]
                .as_array()
                .ok_or_else(invalid)?
                .iter()
                .map(|update| {
                    let hash = digest(update, "payload_sha")?;
                    let id = string(update, "task_id")?.to_owned();
                    let worker = string(update, "device")
                        .or_else(|_| string(update, "device_id"))?
                        .to_owned();
                    let file = source(weights(hash).ok_or_else(|| {
                        domain(
                            ErrorCode::NotFound,
                            "Accepted update is missing from archive",
                        )
                    })?);
                    if file.sha256 != hash {
                        return Err(domain(
                            ErrorCode::HashMismatch,
                            "Accepted update differs from its pinned SHA-256",
                        ));
                    }
                    Ok(Update {
                        id,
                        device: worker,
                        tokens: decode(update["weight"].clone())?,
                        file,
                        mask: None,
                    })
                })
                .collect::<ApiResult<Vec<_>>>()?;
            let round = row["idx"].as_u64().ok_or_else(invalid)? + 1;
            let replay = aggregation::compute(
                source(base),
                updates,
                &mut observed,
                &ComputeRound {
                    profile,
                    frozen: a,
                    round,
                    order: UpdateOrder::Sorted,
                },
            );
            exact &= sha256(base) == parent
                && replay.is_ok()
                && observed == next
                && sha256(next) == child;
            stable &= frozen(next, profile).is_ok_and(|actual| actual == a);
        }
        checks.push(json!({"check":"aggregation recomputed bitwise","ok":exact}));
        checks.push(json!({"check":"frozen A unchanged","ok":stable}));
        if !exact {
            problems.push("recomputed aggregation differs".into());
        }
        if !stable {
            problems.push("frozen A differs".into());
        }
    } else {
        checks.push(json!({"check":"aggregation recomputed bitwise","ok":null,"note":"weights not included"}));
        if document(&files, "README.json")?["includes_weights"] == true {
            problems.push("initial checkpoint is missing".into());
        }
    }
    Ok(
        json!({"ok":problems.is_empty(),"experiment":exp["id"],"run_id":exp["run_id"],"committed_rounds":committed.len(),"checks":checks,"problems":problems}),
    )
}

fn replay_v01(files: &BTreeMap<String, Vec<u8>>) -> ApiResult<Value> {
    let mut ids = files
        .keys()
        .filter_map(|name| {
            name.strip_prefix("round-")?
                .strip_suffix(".safetensors")?
                .parse::<usize>()
                .ok()
        })
        .collect::<Vec<_>>();
    ids.sort_unstable();
    if ids.len() < 2 || ids.len() > 16 || ids.iter().copied().ne(0..ids.len()) {
        return Err(invalid());
    }
    let profile = ComputeProfile::Ministral3b;
    let mut checks = Vec::new();
    let mut rounds = Vec::new();
    let mut frozen_a = None;
    for &i in &ids {
        let bytes = &files[&format!("round-{i}.safetensors")];
        let a = frozen(bytes, profile)?;
        frozen_a.get_or_insert(a);
        checks.push(a);
        rounds.push(json!({"round":i,"bytes":bytes.len(),"sha256":sha256(bytes)}));
    }
    let mut results = Vec::new();
    let a = frozen_a.ok_or_else(invalid)?;
    for i in 0..ids.len() - 1 {
        let base = &files[&format!("round-{i}.safetensors")];
        let child = &files[&format!("round-{}.safetensors", i + 1)];
        let mut original = Vec::new();
        let mut sorted = Vec::new();
        let mut recorded = Vec::new();
        let nodes = [("msi", 41), ("rog", 38), ("mac", 38)];
        let load = || {
            nodes
                .into_iter()
                .map(|(id, tokens)| {
                    let name = format!("update-{i}-{id}.safetensors");
                    let file = files.get(&name).ok_or_else(|| {
                        domain(ErrorCode::NotFound, "Legacy update archive member missing")
                    })?;
                    Ok(Update {
                        id: id.into(),
                        device: id.into(),
                        tokens: tokens as u64,
                        file: source(file),
                        mask: None,
                    })
                })
                .collect::<ApiResult<Vec<_>>>()
        };
        for update in load()? {
            recorded.push(json!({"node":update.device,"weight":update.tokens,"sha256":update.file.sha256,"bytes":update.file.bytes}));
        }
        for (order, out) in [
            (UpdateOrder::Given, &mut original),
            (UpdateOrder::Sorted, &mut sorted),
        ] {
            aggregation::compute(
                source(base),
                load()?,
                out,
                &ComputeRound {
                    profile,
                    frozen: a,
                    round: i as u64 + 1,
                    order,
                },
            )
            .map_err(bridge_error)?;
        }
        let equal = |generated: &[u8]| -> ApiResult<usize> {
            let got =
                kvalah_protocol::tensors::header_from_bytes(generated, Layout::Legacy, 64 << 20)
                    .map_err(bridge_error)?;
            let expected =
                kvalah_protocol::tensors::header_from_bytes(child, Layout::Legacy, 64 << 20)
                    .map_err(bridge_error)?;
            if got.tensors.len() != expected.tensors.len() {
                return Err(invalid());
            }
            got.tensors
                .iter()
                .zip(&expected.tensors)
                .try_fold(0, |diff, (g, e)| {
                    if g.name != e.name || g.shape != e.shape || g.bytes != e.bytes {
                        return Err(invalid());
                    }
                    let section = |x: &kvalah_protocol::tensors::TensorRange| {
                        x.start as usize..(x.start + x.bytes) as usize
                    };
                    Ok(diff
                        + generated[section(g)]
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .zip(child[section(e)].as_chunks::<4>().0)
                            .filter(|(a, b)| a != b)
                            .count())
                })
        };
        let mismatch = equal(&original)?;
        let different = equal(&sorted)?;
        results.push(json!({"round":i,"parent_sha256":sha256(base),"result_sha256":sha256(child),"updates":recorded,
            "bitwise_equal":mismatch==0,"mismatched_values":mismatch,"A_unchanged":checks[i]==checks[i+1],"note_sorted_order_mismatched_values":different}));
    }
    Ok(
        json!({"kind":"kvalah-compute-v0.1-legacy-import","read_only":true,"checkpoints":rounds,"frozen_A_hash":a,
        "frozen_A_constant":checks.iter().all(|c|*c==a),"aggregation":results,
        "verified_all":results.iter().all(|r|r["bitwise_equal"]==true&&r["A_unchanged"]==true),"legacy_unverified_identity":true,
        "legacy_unverified_model_revision":true,"manifest_present":files.contains_key("manifest.json")}),
    )
}

pub(super) async fn legacy_import(app: &App, input: Value) -> ApiResult<Value> {
    let path: PathBuf = decode(input["file"].clone())?;
    let value = tokio::task::spawn_blocking(move || replay_v01(&read_archive(&path, true)?))
        .await
        .map_err(|_| unavailable())??;
    app.data
        .replace(
            "compute-native-legacy.json",
            &serde_json::to_vec(&value).map_err(|_| invalid())?,
        )
        .map_err(bridge_error)?;
    Ok(value)
}
