use crate::{canonical, error, evaluation::Split, round::TrainRow};
use kvalah_core::{ErrorCode, Result, Sha256Digest};
use kvalah_protocol::hash::sha256;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_PAYLOAD: usize = 16 << 20;
const MAX_ROWS: usize = 100_000;
const SPLITS: [&str; 3] = ["train", "validation", "test"];

#[derive(Deserialize)]
struct Shard {
    dataset_id: String,
    revision: String,
    split: String,
    index: usize,
    rows: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    id: String,
    group_digest: Sha256Digest,
    #[serde(flatten)]
    training: TrainRow,
}

#[derive(Deserialize)]
struct Reference {
    sha256: Sha256Digest,
    rows: usize,
}

pub struct Selection {
    pub rows: usize,
    pub tokens: u64,
    pub context: usize,
    pub tokenizer: Sha256Digest,
    pub bytes: Vec<u8>,
    pub groups: BTreeMap<[u8; 32], &'static str>,
}

/// Read a contiguous window from a previously audited, immutable manifest.
pub fn train_window(
    manifest: &Value,
    start: usize,
    count: usize,
    read: impl FnMut(Sha256Digest) -> Result<Vec<u8>>,
) -> Result<Vec<TrainRow>> {
    train_labeled_window(manifest, start, count, read)
        .map(|rows| rows.into_iter().map(|(_, row)| row).collect())
}

pub fn train_labeled_window(
    manifest: &Value,
    start: usize,
    count: usize,
    mut read: impl FnMut(Sha256Digest) -> Result<Vec<u8>>,
) -> Result<Vec<(String, TrainRow)>> {
    let invalid = || {
        error(
            ErrorCode::DatasetInvalid,
            "Train window differs from the registered manifest",
        )
    };
    let stop = start.checked_add(count).ok_or_else(invalid)?;
    let list: Vec<Reference> =
        serde_json::from_value(manifest["shards"]["train"].clone()).map_err(|_| invalid())?;
    let mut offset = 0_usize;
    let mut selected = Vec::new();
    for (index, reference) in list.iter().enumerate() {
        let end = offset.checked_add(reference.rows).ok_or_else(invalid)?;
        if end > start && offset < stop {
            let raw = read(reference.sha256)?;
            if raw.len() > MAX_PAYLOAD || sha256(&raw) != reference.sha256 {
                return Err(invalid());
            }
            let data: Shard = serde_json::from_slice(&raw).map_err(|_| invalid())?;
            if data.split != "train"
                || data.index != index
                || data.rows.len() != reference.rows
                || data.dataset_id != manifest["dataset_id"]
                || data.revision != manifest["revision"]
            {
                return Err(invalid());
            }
            selected.extend(
                data.rows
                    .into_iter()
                    .skip(start.saturating_sub(offset))
                    .take(stop.min(end) - offset.max(start))
                    .map(|r| (r.id, r.training)),
            );
        }
        offset = end;
        if offset >= stop {
            break;
        }
    }
    if selected.len() != count {
        return Err(invalid());
    }
    Ok(selected)
}

/// Recompute the immutable group audit from all three splits while retaining
/// only the requested holdout rows. Never provide Train bytes to Evaluation.
pub fn select_for_evaluation(
    manifest: &Value,
    expected_hash: Sha256Digest,
    selected: Split,
    read: impl FnMut(Sha256Digest) -> Result<Vec<u8>>,
) -> Result<Selection> {
    let split = match selected {
        Split::Validation => "validation",
        Split::Test => "test",
    };
    scan(manifest, expected_hash, Some(split), read)
}

/// At import, check all three snapshots without collecting any training or evaluation payload.
pub fn validate_import(
    manifest: &Value,
    expected_hash: Sha256Digest,
    read: impl FnMut(Sha256Digest) -> Result<Vec<u8>>,
) -> Result<()> {
    scan(manifest, expected_hash, None, read).map(|_| ())
}

fn scan(
    manifest: &Value,
    expected_hash: Sha256Digest,
    selected: Option<&str>,
    mut read: impl FnMut(Sha256Digest) -> Result<Vec<u8>>,
) -> Result<Selection> {
    let invalid = || {
        error(
            ErrorCode::DatasetInvalid,
            "dataset split differs from its registered manifest",
        )
    };
    if sha256(&canonical(manifest, MAX_PAYLOAD)?) != expected_hash
        || manifest["license"]
            .as_str()
            .is_none_or(|s| s.trim().is_empty())
        || manifest["shards"]
            .as_object()
            .is_none_or(|m| m.len() != SPLITS.len())
    {
        return Err(invalid());
    }
    let context = manifest["max_length"]
        .as_u64()
        .filter(|n| (2..=8192).contains(n))
        .ok_or_else(invalid)? as usize;
    let tokenizer = manifest["tokenizer_hash"]
        .as_str()
        .ok_or_else(invalid)?
        .parse()
        .map_err(|_| invalid())?;
    if selected.is_some_and(|split| {
        manifest["split_counts"][split]
            .as_u64()
            .is_none_or(|n| !(1..=4096).contains(&n))
    }) {
        return Err(invalid());
    }
    let mut group_split = BTreeMap::new();
    let mut ids = BTreeSet::new();
    let mut counts = BTreeMap::new();
    let mut fingerprints = BTreeMap::new();
    let mut output = Vec::new();
    let mut output_tokens = 0;
    let mut output_size = 128;
    for split in SPLITS {
        let refs: Vec<Reference> =
            serde_json::from_value(manifest["shards"][split].clone()).map_err(|_| invalid())?;
        if refs.len() > MAX_ROWS {
            return Err(invalid());
        }
        let mut split_groups = BTreeSet::new();
        let mut row_count = 0;
        let mut token_count = 0;
        let mut processed = 0;
        for (index, reference) in refs.iter().enumerate() {
            let raw = read(reference.sha256)?;
            if raw.len() > MAX_PAYLOAD || sha256(&raw) != reference.sha256 {
                return Err(invalid());
            }
            let shard: Shard = serde_json::from_slice(&raw).map_err(|_| invalid())?;
            if shard.split != split
                || shard.index != index
                || manifest["dataset_id"] != shard.dataset_id
                || manifest["revision"] != shard.revision
                || shard.rows.len() != reference.rows
            {
                return Err(invalid());
            }
            row_count += shard.rows.len();
            for row in shard.rows {
                if ids.len() == MAX_ROWS || !ids.insert(row.id) {
                    return Err(invalid());
                }
                if group_split
                    .insert(*row.group_digest.as_bytes(), split)
                    .is_some_and(|prior| prior != split)
                {
                    return Err(error(
                        ErrorCode::DatasetSplitOverlap,
                        "dialogue group occurs in multiple splits",
                    ));
                }
                split_groups.insert(row.group_digest.to_string());
                token_count += row.training.supervised(context)?;
                processed += row.training.input_ids.len() as u64;
                if selected == Some(split) {
                    output_size += serde_json::to_vec(&row.training)
                        .map_err(|_| invalid())?
                        .len()
                        + 1;
                    if output_size > MAX_PAYLOAD || output.len() == 4096 {
                        return Err(error(
                            ErrorCode::TooLarge,
                            "evaluation split exceeds its transfer budget",
                        ));
                    }
                    output.push(row.training);
                }
            }
        }
        if manifest["split_counts"][split] != row_count {
            return Err(invalid());
        }
        if selected.is_none()
            && (manifest["tokens_by_split"][split]["supervised"] != token_count
                || manifest["tokens_by_split"][split]["processed"] != processed)
        {
            return Err(error(
                ErrorCode::TokenMismatch,
                "imported split token counts differ",
            ));
        }
        if selected == Some(split) {
            if token_count == 0 || manifest["tokens_by_split"][split]["supervised"] != token_count {
                return Err(error(
                    ErrorCode::TokenMismatch,
                    "evaluation split token count differs",
                ));
            }
            output_tokens = token_count;
        }
        counts.insert(split, split_groups.len());
        fingerprints.insert(split, sha256(&canonical(&split_groups, MAX_PAYLOAD)?));
    }
    if manifest["group_audit"] != json!({"version":1,"counts":counts,"fingerprints":fingerprints}) {
        return Err(invalid());
    }
    Ok(Selection {
        rows: output.len(),
        tokens: output_tokens,
        context,
        tokenizer,
        groups: group_split,
        bytes: selected
            .map(|split| canonical(&json!({"split":split,"rows":output}), MAX_PAYLOAD))
            .transpose()?
            .unwrap_or_default(),
    })
}
