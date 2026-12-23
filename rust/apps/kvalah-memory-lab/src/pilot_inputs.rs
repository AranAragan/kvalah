//! Reproduce the frozen pilot's input checks from pinned, local files.
use crate::{LEN, bad, check, hash, hex, parse_id, short_pages::PROTOCOL};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read, Seek, SeekFrom},
    time::{SystemTime, UNIX_EPOCH},
};

const TOKENS: &str = "c84b6fc1f1d5a18fea0c01e3402ef2228abea88652812f7785ab7e59fff0e49c";
const DONOR: &str = "58858233513d76b8703e72eed6ce16807b523328188e13329257fb9594462945";
const DONOR_BYTES: u64 = 3_554_214_621;
const VOCABULARY: u64 = 151_936;
const WIDTH: u64 = 1_536;
const TENSOR_BYTES: u64 = VOCABULARY * LEN as u64;
const EMBEDDING: &str = "model.embed_tokens.weight";
const HEAD: &str = "lm_head.weight";
const HEAD_TOKENS: [u32; 4] = [362, 425, 356, 422];

const SPLITS: [Split; 3] = [
    Split {
        name: "train",
        donor_file: "extract.json",
        donor_key: "extract",
        target_file: "train-target.json",
        target_key: "fit",
    },
    Split {
        name: "validation",
        donor_file: "validation-donor.json",
        donor_key: "score-donor",
        target_file: "validation-target.json",
        target_key: "score-target",
    },
    Split {
        name: "test",
        donor_file: "test-donor.json",
        donor_key: "score-donor",
        target_file: "test-target.json",
        target_key: "score-target",
    },
];

#[derive(Clone, Copy)]
struct Split {
    name: &'static str,
    donor_file: &'static str,
    donor_key: &'static str,
    target_file: &'static str,
    target_key: &'static str,
}

#[derive(Deserialize)]
pub struct FrozenTokens {
    plan: String,
    roles: BTreeMap<String, TokenSplit>,
}

#[derive(Deserialize)]
struct TokenSplit {
    n: usize,
    files: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Aligned {
    aligned: Vec<Vec<String>>,
}

#[derive(Deserialize)]
struct Query {
    query: Vec<Vec<String>>,
}

#[derive(Deserialize)]
struct Prompt {
    #[serde(alias = "question")]
    prompt: Vec<u32>,
}

#[derive(Debug, Default, Serialize)]
struct Coverage {
    tokens: usize,
    hits: usize,
    by_n: BTreeMap<usize, usize>,
    no_match: usize,
    distinct_keys: usize,
}

#[derive(Serialize)]
pub struct KeyCoverage {
    protocol: &'static str,
    train_keys: usize,
    raw_fp16: usize,
    keys_sha256: String,
    roles: BTreeMap<&'static str, Coverage>,
}

#[derive(Deserialize)]
struct Tensor {
    dtype: String,
    shape: [u64; 2],
    data_offsets: [u64; 2],
}

#[derive(Serialize)]
struct RowRead {
    n: usize,
    bytes: usize,
    checked: usize,
    sha256: String,
}

#[derive(Serialize)]
struct RowProbe {
    #[serde(rename = "model.embed_tokens.weight")]
    embedding: RowRead,
    #[serde(rename = "lm_head.weight")]
    head: RowRead,
    total_estimate_including_header: u64,
}

#[derive(Serialize)]
pub struct RowPlan {
    purpose: &'static str,
    roles: BTreeMap<&'static str, RowProbe>,
    time: u64,
    ceiling: u64,
    overhead: u64,
    protocol: &'static str,
}

impl FrozenTokens {
    pub fn verify(raw: &[u8]) -> io::Result<Self> {
        check(hash(raw) == parse_id(TOKENS)?)?;
        let manifest: Self = serde_json::from_slice(raw)?;
        check(manifest.plan == PROTOCOL && manifest.roles.len() == SPLITS.len())?;
        Ok(manifest)
    }

    fn rows<T: DeserializeOwned>(
        &self,
        split: Split,
        file: &str,
        key: &str,
        raw: &[u8],
    ) -> io::Result<Vec<T>> {
        let evidence = self.roles.get(split.name).ok_or_else(bad)?;
        let pin = evidence.files.get(key).ok_or_else(bad)?;
        if hash(raw) != parse_id(pin)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("frozen token rows changed: {file}"),
            ));
        }
        let rows: Vec<T> = serde_json::from_slice(raw)?;
        check(rows.len() == evidence.n)?;
        Ok(rows)
    }

    pub fn coverage(
        &self,
        mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    ) -> io::Result<KeyCoverage> {
        let train = SPLITS[0];
        let extraction: Vec<Aligned> = self.rows(
            train,
            train.donor_file,
            train.donor_key,
            &read(train.donor_file)?,
        )?;
        let keys = supported_keys(&extraction);
        let roles = SPLITS
            .into_iter()
            .map(|split| {
                let rows: Vec<Query> = self.rows(
                    split,
                    split.target_file,
                    split.target_key,
                    &read(split.target_file)?,
                )?;
                Ok((split.name, coverage(&rows, &keys)))
            })
            .collect::<io::Result<_>>()?;
        let mut digest = Sha256::new();
        for key in &keys {
            digest.update(key.as_bytes());
        }
        Ok(KeyCoverage {
            protocol: PROTOCOL,
            train_keys: keys.len(),
            raw_fp16: keys.len() * LEN,
            keys_sha256: hex(&digest.finalize()),
            roles,
        })
    }

    pub fn compare_model_rows(
        &self,
        model: &mut (impl Read + Seek),
        mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    ) -> io::Result<RowPlan> {
        verify_donor(model)?;
        let mut size = [0; 8];
        model.read_exact(&mut size)?;
        let header_len = u64::from_le_bytes(size);
        check((1..=1024 * 1024).contains(&header_len))?;
        let mut header_bytes = vec![0; header_len as usize];
        model.read_exact(&mut header_bytes)?;
        let header: serde_json::Value = serde_json::from_slice(&header_bytes)?;
        let start = header_len + 8;
        let embedding = tensor_start(&header, EMBEDDING, start)?;
        let head = tensor_start(&header, HEAD, start)?;
        let roles = SPLITS
            .into_iter()
            .map(|split| {
                let prompts: Vec<Prompt> = self.rows(
                    split,
                    split.donor_file,
                    split.donor_key,
                    &read(split.donor_file)?,
                )?;
                let ids: Vec<_> = prompts
                    .iter()
                    .flat_map(|row| row.prompt.iter().copied())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let embedding = compare_rows(
                    model,
                    embedding,
                    &ids,
                    prompts.iter().flat_map(|row| row.prompt.iter().copied()),
                )?;
                let head = compare_rows(
                    model,
                    head,
                    &HEAD_TOKENS,
                    prompts.iter().flat_map(|_| HEAD_TOKENS),
                )?;
                Ok((
                    split.name,
                    RowProbe {
                        embedding,
                        head,
                        total_estimate_including_header: DONOR_BYTES - 2 * TENSOR_BYTES
                            + LEN as u64 * (ids.len() + HEAD_TOKENS.len()) as u64,
                    },
                ))
            })
            .collect::<io::Result<_>>()?;
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        Ok(RowPlan {
            purpose: "offline row lookup, bytewise compare, no forward pass",
            roles,
            time: time.as_nanos().try_into().map_err(io::Error::other)?,
            ceiling: DONOR_BYTES - 2 * TENSOR_BYTES
                + LEN as u64 * (1625 + HEAD_TOKENS.len() as u64),
            overhead: 768 * 1024 * 1024,
            protocol: PROTOCOL,
        })
    }
}

fn supported_keys(rows: &[Aligned]) -> BTreeSet<&str> {
    let mut support = BTreeMap::<&str, usize>::new();
    for row in rows {
        let unique: BTreeSet<_> = row.aligned.iter().flatten().map(String::as_str).collect();
        for key in unique {
            *support.entry(key).or_default() += 1;
        }
    }
    support
        .into_iter()
        .filter_map(|(key, n)| (n >= 2).then_some(key))
        .collect()
}

fn coverage(rows: &[Query], keys: &BTreeSet<&str>) -> Coverage {
    let mut result = Coverage::default();
    let mut needed = BTreeSet::new();
    for row in rows {
        let before = result.hits;
        for group in &row.query {
            result.tokens += 1;
            if let Some((i, key)) = group
                .iter()
                .enumerate()
                .find(|(_, key)| keys.contains(key.as_str()))
            {
                *result.by_n.entry(group.len() - i).or_default() += 1;
                needed.insert(key.as_str());
                result.hits += 1;
            }
        }
        result.no_match += usize::from(before == result.hits);
    }
    result.distinct_keys = needed.len();
    result
}

fn verify_donor(model: &mut (impl Read + Seek)) -> io::Result<()> {
    check(model.seek(SeekFrom::End(0))? == DONOR_BYTES)?;
    model.rewind()?;
    let mut digest = Sha256::new();
    // Use one sequential read; individual row verification below seeks only to the selected ranges.
    let mut remaining = DONOR_BYTES;
    let mut buffer = [0_u8; 64 * 1024];
    while remaining != 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        model.read_exact(&mut buffer[..count])?;
        digest.update(&buffer[..count]);
        remaining -= count as u64;
    }
    if hex(&digest.finalize()) != DONOR {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frozen donor image changed",
        ));
    }
    model.rewind()
}

fn tensor_start(header: &serde_json::Value, name: &str, start: u64) -> io::Result<u64> {
    let tensor: Tensor = serde_json::from_value(header.get(name).ok_or_else(bad)?.clone())?;
    let [first, last] = tensor.data_offsets;
    check(
        tensor.shape == [VOCABULARY, WIDTH]
            && tensor.dtype == "BF16"
            && last.checked_sub(first) == Some(TENSOR_BYTES)
            && start
                .checked_add(last)
                .is_some_and(|end| end <= DONOR_BYTES),
    )?;
    Ok(start + first)
}

fn compare_rows(
    model: &mut (impl Read + Seek),
    start: u64,
    selected: &[u32],
    expanded: impl Iterator<Item = u32>,
) -> io::Result<RowRead> {
    let mut gathered = Vec::with_capacity(selected.len() * LEN);
    let mut indices = BTreeMap::new();
    for (index, &id) in selected.iter().enumerate() {
        check(u64::from(id) < VOCABULARY && indices.insert(id, index).is_none())?;
        model.seek(SeekFrom::Start(start + u64::from(id) * LEN as u64))?;
        let begin = gathered.len();
        gathered.resize(begin + LEN, 0);
        model.read_exact(&mut gathered[begin..])?;
    }
    let mut checked = 0;
    let mut raw = [0; LEN];
    for id in expanded {
        let offset = indices.get(&id).ok_or_else(bad)? * LEN;
        model.seek(SeekFrom::Start(start + u64::from(id) * LEN as u64))?;
        model.read_exact(&mut raw)?;
        check(raw == gathered[offset..offset + LEN])?;
        checked += 1;
    }
    Ok(RowRead {
        n: selected.len(),
        bytes: gathered.len(),
        checked,
        sha256: hex(&hash(&gathered)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_uses_support_across_questions_and_the_first_match() -> io::Result<()> {
        let aligned = serde_json::from_str::<Vec<Aligned>>(
            r#"[{"aligned":[["rare","both"],["rare"]]},{"aligned":[["both","short"]]},{"aligned":[["short"]]}]"#,
        )?;
        let keys = supported_keys(&aligned);
        assert_eq!(keys, BTreeSet::from(["both", "short"]));
        let rows = serde_json::from_str::<Vec<Query>>(
            r#"[{"query":[["rare","both","short"],["short"],[]]},{"query":[["rare"]]}]"#,
        )?;
        let result = coverage(&rows, &keys);
        assert_eq!(result.by_n, BTreeMap::from([(1, 1), (2, 1)]));
        assert_eq!(
            (
                result.tokens,
                result.hits,
                result.no_match,
                result.distinct_keys
            ),
            (4, 2, 1, 2)
        );
        assert!(FrozenTokens::verify(br#"{"plan":"changed"}"#).is_err());
        Ok(())
    }

    #[test]
    fn model_row_probe_preserves_order_and_checks_expansion() -> io::Result<()> {
        let mut model = io::Cursor::new([[0_u8; LEN], [1; LEN], [2; LEN]].concat());
        let result = compare_rows(&mut model, 0, &[2, 0], [2, 0, 2].into_iter())?;
        assert_eq!(result.sha256, hex(&hash(&[[2_u8; LEN], [0; LEN]].concat())));
        assert_eq!((result.n, result.bytes, result.checked), (2, 2 * LEN, 3));
        assert!(compare_rows(&mut model, 0, &[2, 2], [2].into_iter()).is_err());
        assert!(compare_rows(&mut model, 0, &[2, 0], [1].into_iter()).is_err());
        assert!(compare_rows(&mut model, 0, &[3], [3].into_iter()).is_err());
        Ok(())
    }
}
