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
    #[serde(default)]
    tokenizer_contract_sha256: Option<Sha256Digest>,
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

/// Only legacy datasets may omit the binding entirely. The digest commits
/// to encoding inputs, independently of the host running numerical training.
pub fn encoding(manifest: &Value) -> Result<Option<Sha256Digest>> {
    let invalid = || error(ErrorCode::TokenMismatch, "inconsistent tokenizer identity");
    if !manifest.as_object().is_some_and(|x| {
        x.contains_key("tokenizer_contract") || x.contains_key("tokenizer_contract_sha256")
    }) {
        return Ok(None);
    }
    let c = &manifest["tokenizer_contract"];
    let digest = sha256(&canonical(c, MAX_PAYLOAD)?);
    let supported = match c["version"].as_str() {
        Some("kvalah-tokenization/1") => c["python"].is_object(),
        Some("kvalah-tokenization/2") => {
            let expected = match c["backend"].as_str() {
                Some("mistral_common") if c["artifacts"]["tekken.json"].is_string() => {
                    json!({"transformers":"5.24.1","mistral-common":"1.13.1","tiktoken":"0.14.0"})
                }
                Some("transformers_fast")
                    if c["artifacts"]["tokenizer.json"].is_string()
                        && c["artifacts"].as_object().is_some_and(|a| {
                            !a.keys()
                                .any(|k| k.ends_with(".model") || k == "tekken.json")
                        }) =>
                {
                    json!({"transformers":"5.24.1","tokenizers":"0.23.3","Jinja2":"3.1.6"})
                }
                _ => return Err(invalid()),
            };
            c["packages"] == expected
                && c.get("python").is_none()
                && c["mask"] == "verified-assistant-prefix-v1"
                && c["attention"] == "causal-unpadded"
                && c["truncation"] == "reject-entire-row"
                && c["bos_eos"] == "template-only"
        }
        _ => false,
    };
    if !supported
        || manifest["tokenizer_contract_sha256"] != json!(digest)
        || !matches!(
            c["backend"].as_str(),
            Some("mistral_common" | "transformers_fast")
        )
        || c["options"] != manifest["tokenizer_options"]
        || c["max_length"] != manifest["max_length"]
        || c["tokenizer_hash"] != manifest["tokenizer_hash"]
        || c["chat_template_hash"] != manifest["chat_template_hash"]
        || c["model"]["revision"]
            .as_str()
            .is_none_or(|x| x.len() != 40 || !x.bytes().all(|v| v.is_ascii_hexdigit()))
        || serde_json::from_value::<Sha256Digest>(c["model"]["files_digest"].clone()).is_err()
        || c["artifacts"].as_object().is_none_or(|a| {
            a.is_empty()
                || a.values()
                    .any(|h| serde_json::from_value::<Sha256Digest>(h.clone()).is_err())
        })
        || !c["options"].is_object()
        || !c["packages"].is_object()
    {
        return Err(invalid());
    }
    Ok(Some(digest))
}

#[test]
fn reject_encoding_drift() {
    let h = "a".repeat(64);
    let c = json!({"version":"kvalah-tokenization/1","max_length":64,"tokenizer_hash":h,"chat_template_hash":h,
    "options":{},"artifacts":{"tekken.json":h},"model":{"revision":"b".repeat(40),"files_digest":h},"backend":"mistral_common","packages":{},"python":{}});
    let digest = sha256(&canonical(&c, MAX_PAYLOAD).unwrap());
    let mut m =
        json!({"max_length":64,"tokenizer_hash":h,"chat_template_hash":h,"tokenizer_options":{}});
    assert!(encoding(&m).unwrap().is_none());
    m["tokenizer_contract"] = c;
    assert!(encoding(&m).is_err());
    m["tokenizer_contract_sha256"] = json!(digest);
    assert_eq!(encoding(&m).unwrap(), Some(digest));
    m["max_length"] = json!(65);
    assert!(encoding(&m).is_err());
    m["max_length"] = json!(64);
    m["tokenizer_contract"]["backend"] = json!("transformers_fast");
    assert!(encoding(&m).is_err());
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
    let token_id = encoding(manifest)?;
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
            if data.tokenizer_contract_sha256 != token_id
                || data.split != "train"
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
    let token_id = encoding(manifest)?;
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
            if shard.tokenizer_contract_sha256 != token_id
                || shard.split != split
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
