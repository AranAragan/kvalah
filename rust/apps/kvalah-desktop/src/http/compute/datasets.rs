//! Central tokenization and an immutable, verified three-way dataset import.
use super::{
    participation::domain,
    preparation::{self, LocalContext},
    *,
};
use icu_normalizer::ComposingNormalizer;
use kvalah_core::ErrorCode;
use kvalah_fusion::round::TrainRow;
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    hash::sha256,
};
use kvalah_scheduler::Workload;
use regex::Regex;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
    sync::LazyLock,
};

const SPLITS: [&str; 3] = ["train", "validation", "test"];
const LICENSES: &[&str] = &[
    "CC0-1.0",
    "CC-BY-4.0",
    "CC-BY-SA-4.0",
    "MIT",
    "Apache-2.0",
    "BSD-3-Clause",
    "ODC-By-1.0",
    "CDLA-Permissive-2.0",
];

#[derive(Deserialize)]
struct Request {
    file: Option<PathBuf>,
    #[serde(default)]
    fixture: bool,
    dataset_id: Option<String>,
    revision: Option<String>,
    max_length: Option<u64>,
    source: Option<String>,
    provenance: Option<String>,
    seed: Option<u64>,
}

struct Grouped {
    row: Value,
    split: usize,
    digest: Sha256Digest,
}

struct Prepared {
    rows: Vec<Grouped>,
    excluded: Vec<Value>,
    rejected: Vec<Value>,
    stats: Value,
    licenses: BTreeSet<String>,
    sources: BTreeSet<String>,
    synthetic: bool,
}

struct AssembledDataset {
    manifest: Value,
    shards: BTreeMap<[u8; 32], Vec<u8>>,
    rejected: Vec<Value>,
    excluded: Vec<Value>,
}

pub(super) fn canonical(value: &Value) -> ApiResult<Vec<u8>> {
    canonical_json(
        &serde_json::to_vec(value).map_err(|_| invalid())?,
        Limits::default(),
    )
    .map_err(bridge_error)
}

pub(super) fn digest_json(value: &Value) -> ApiResult<Sha256Digest> {
    Ok(sha256(&canonical(value)?))
}

pub(super) fn read_file(path: &Path, limit: u64) -> ApiResult<Vec<u8>> {
    if !path.is_absolute() {
        return Err(invalid());
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(invalid)?;
    let root = Directory::open(path.parent().ok_or_else(invalid)?).map_err(bridge_error)?;
    root.read(name, limit)
        .map_err(bridge_error)?
        .ok_or_else(|| domain(ErrorCode::NotFound, "The selected file is missing"))
}

static FILTERS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    [
    ("email",r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}"),
    ("phone",r"(?:\+[0-9]{1,3}[\s-]?)?(?:\([0-9]{2,4}\)[\s-]?)?[0-9]{3}[\s-][0-9]{2,3}[\s-][0-9]{2,4}\b"),
    ("ipv4",r"\b(?:25[0-5]|2[0-4][0-9]|1?[0-9]?[0-9])(?:\.(?:25[0-5]|2[0-4][0-9]|1?[0-9]?[0-9])){3}\b"),
    ("private_key",r"-----BEGIN [A-Z ]*PRIVATE KEY-----"),
    ("api_key",r"\b(?:sk-[A-Za-z0-9_-]{16,}|ghp_[A-Za-z0-9]{20,}|gho_[A-Za-z0-9]{20,}|xox[abp]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16}|hf_[A-Za-z0-9]{20,}|AIza[0-9A-Za-z_-]{30,})\b"),
    ("secret_assignment",r#"(?i)\b(?:api[_-]?key|secret|password|passwd|token)\s*[:=]\s*["']?[^\s"']{8,}"#),
    ("card",r"\b(?:[0-9][ -]?){13,19}\b"),
].into_iter().map(|(label,pattern)|(label,Regex::new(pattern).expect("constant dataset filter"))).collect()
});

static NON_TEXT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}\s]").unwrap());

fn normalized(s: &str) -> String {
    let nfkc = ComposingNormalizer::new_nfkc().normalize(s).to_lowercase();
    NON_TEXT
        .replace_all(&nfkc, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn pii(s: &str) -> Vec<&'static str> {
    FILTERS
        .iter()
        .filter_map(|(label, re)| {
            re.find_iter(s)
                .any(|m| match *label {
                    "ipv4" => m.as_str() != "127.0.0.1",
                    "card" => {
                        let digits = m
                            .as_str()
                            .bytes()
                            .filter(u8::is_ascii_digit)
                            .map(|b| u32::from(b - b'0'))
                            .collect::<Vec<_>>();
                        (13..=19).contains(&digits.len())
                            && digits
                                .iter()
                                .rev()
                                .enumerate()
                                .map(|(i, &d)| {
                                    if i % 2 == 1 {
                                        if d > 4 { d * 2 - 9 } else { d * 2 }
                                    } else {
                                        d
                                    }
                                })
                                .sum::<u32>()
                                % 10
                                == 0
                    }
                    _ => true,
                })
                .then_some(*label)
        })
        .collect()
}

fn why(row: &Value) -> Option<&'static str> {
    if !row.is_object() {
        return Some("not_object");
    }
    if row["id"].as_str().is_none_or(|s| {
        !(1..=80).contains(&s.len())
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
    }) {
        return Some("bad_id");
    }
    let Some(messages) = row["messages"]
        .as_array()
        .filter(|r| (1..=32).contains(&r.len()))
    else {
        return Some("bad_messages");
    };
    for (i, m) in messages.iter().enumerate() {
        if !matches!(m["role"].as_str(), Some("user" | "assistant" | "system")) {
            return Some("unsupported_role");
        }
        if m["role"] == "system" && i > 0 {
            return Some("system_not_first");
        }
        if m["content"]
            .as_str()
            .is_none_or(|s| s.trim().is_empty() || s.encode_utf16().count() > 16_000)
        {
            return Some("bad_content");
        }
        if m.as_object().is_none_or(|x| x.len() != 2) {
            return Some("unsupported_message_field");
        }
    }
    if messages.last().is_none_or(|m| m["role"] != "assistant") {
        return Some("last_message_not_assistant");
    }
    for (field, code) in [
        ("domain", "bad_domain"),
        ("language", "bad_language"),
        ("source", "bad_source"),
        ("license", "bad_license"),
        ("group_id", "bad_group_id"),
    ] {
        if row.get(field).is_some_and(|v| !v.is_string()) {
            return Some(code);
        }
    }
    if row.get("quality_flags").is_some_and(|x| {
        x.as_array()
            .is_none_or(|a| a.iter().any(|x| !x.is_string()))
    }) {
        return Some("bad_quality_flags");
    }
    None
}

fn root(parents: &mut [usize], mut i: usize) -> usize {
    while parents[i] != i {
        parents[i] = parents[parents[i]];
        i = parents[i];
    }
    i
}

fn union(parents: &mut [usize], a: usize, b: usize) -> bool {
    let a = root(parents, a);
    let b = root(parents, b);
    parents[a.max(b)] = a.min(b);
    a != b
}

fn signature(text: &str) -> [u32; 64] {
    let words = text.split(' ').collect::<Vec<_>>();
    let mut result = [u32::MAX; 64];
    for start in 0..words.len().saturating_sub(2).max(1) {
        let hash = sha256(
            words[start..(start + 3).min(words.len())]
                .join(" ")
                .as_bytes(),
        );
        for (i, v) in result.iter_mut().enumerate() {
            let offset = (i * 4) % 32;
            let n = u32::from_le_bytes(hash.as_bytes()[offset..offset + 4].try_into().unwrap())
                ^ ((i as u32 + 1).wrapping_mul(0x9e3779b1));
            *v = (*v).min(n);
        }
    }
    result
}

fn prepare(bytes: &[u8], seed: u64) -> ApiResult<Prepared> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        domain(
            ErrorCode::DatasetInvalid,
            "Dataset must be valid UTF-8 JSONL",
        )
    })?;
    let mut prepared = Prepared {
        rows: Vec::new(),
        excluded: Vec::new(),
        rejected: Vec::new(),
        stats: Value::Null,
        licenses: BTreeSet::new(),
        sources: BTreeSet::new(),
        synthetic: true,
    };
    let mut kept = Vec::<Value>::new();
    let mut signatures = Vec::new();
    let mut parents = Vec::new();
    let mut groups = BTreeMap::new();
    let mut exact = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let (mut input, mut duplicate, mut missing, mut disallowed, mut near) = (0, 0, 0, 0, 0);
    let mut flags = BTreeMap::<&str, usize>::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if line.len() > 64 << 10 {
            prepared
                .rejected
                .push(json!({"line":i+1,"reason":"line_too_long"}));
            continue;
        }
        let row: Value = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(_) => {
                prepared
                    .rejected
                    .push(json!({"line":i+1,"reason":"invalid_json"}));
                continue;
            }
        };
        if let Some(reason) = why(&row) {
            prepared.rejected.push(json!({"line":i+1,"id":row["id"].as_str().map(|id|id.chars().take(80).collect::<String>()),"reason":reason}));
            continue;
        }
        input += 1;
        if input > 100_000 {
            return Err(domain(ErrorCode::TooLarge, "Dataset exceeds the row limit"));
        }
        let id = row["id"].as_str().unwrap();
        if let Some(license) = row["license"].as_str().filter(|v| !v.is_empty()) {
            prepared.licenses.insert(license.into());
        }
        if let Some(source) = row["source"].as_str().filter(|v| !v.is_empty()) {
            prepared.sources.insert(source.into());
        }
        prepared.synthetic &= row["quality_flags"]
            .as_array()
            .is_some_and(|f| f.contains(&json!("synthetic")));
        if !seen.insert(id.to_owned()) {
            prepared
                .excluded
                .push(json!({"id":id,"reason":"duplicate_id"}));
            continue;
        }
        let Some(license) = row["license"].as_str().filter(|v| !v.is_empty()) else {
            missing += 1;
            prepared
                .excluded
                .push(json!({"id":id,"reason":"license_missing"}));
            continue;
        };
        if !LICENSES.contains(&license) {
            disallowed += 1;
            prepared
                .excluded
                .push(json!({"id":id,"reason":"license_not_allowed"}));
            continue;
        }
        let dialogue = row["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                format!(
                    "{}: {}",
                    m["role"].as_str().unwrap(),
                    m["content"].as_str().unwrap()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let found = pii(&dialogue);
        if !found.is_empty() {
            for f in &found {
                *flags.entry(f).or_default() += 1;
            }
            prepared
                .excluded
                .push(json!({"id":id,"reason":format!("pii_or_secret:{}",found.join(","))}));
            continue;
        }
        let text = normalized(&dialogue);
        let hash = sha256(text.as_bytes());
        let group = row["group_id"]
            .as_str()
            .map(|s| {
                ComposingNormalizer::new_nfkc()
                    .normalize(s)
                    .trim()
                    .to_owned()
            })
            .filter(|s| !s.is_empty());
        let index = if let Some(&index) = exact.get(hash.as_bytes()) {
            let first: &Value = &kept[index];
            duplicate += 1;
            prepared.excluded.push(json!({"id":id,"reason":format!("exact_duplicate_of:{}",first["id"].as_str().unwrap())}));
            index
        } else {
            let index = kept.len();
            exact.insert(*hash.as_bytes(), index);
            parents.push(index);
            signatures.push(signature(&text));
            kept.push(row);
            index
        };
        if let Some(group) = group {
            if let Some(&prior) = groups.get(&group) {
                union(&mut parents, prior, index);
            } else {
                groups.insert(group, index);
            }
        }
    }
    // Locality-sensitive buckets avoid an all-pairs scan. The limit fails closed on unusually dense input.
    let mut buckets = HashMap::<(usize, [u32; 4]), Vec<usize>>::new();
    let mut comparisons = 0_u64;
    for (i, sig) in signatures.iter().enumerate() {
        let mut candidates = HashSet::new();
        for (band, part) in sig.as_chunks::<4>().0.iter().enumerate() {
            let key = (band, *part);
            let bucket = buckets.entry(key).or_default();
            for &j in bucket.iter() {
                if !candidates.insert(j) || root(&mut parents, j) == root(&mut parents, i) {
                    continue;
                }
                comparisons += 1;
                if comparisons > 8_000_000 {
                    return Err(domain(
                        ErrorCode::TooLarge,
                        "Near-duplicate comparison budget exhausted",
                    ));
                }
                if sig
                    .iter()
                    .zip(signatures[j])
                    .filter(|(a, b)| **a == *b)
                    .count()
                    >= 55
                    && union(&mut parents, j, i)
                {
                    near += 1;
                }
            }
            bucket.push(i);
        }
    }
    let identities = kept
        .iter()
        .map(|row| {
            row["group_id"]
                .as_str()
                .map(|s| {
                    ComposingNormalizer::new_nfkc()
                        .normalize(s)
                        .trim()
                        .to_owned()
                })
                .filter(|s| !s.is_empty())
                .map(|s| format!("g:{s}"))
                .unwrap_or_else(|| format!("r:{}", row["id"].as_str().unwrap()))
        })
        .collect::<Vec<_>>();
    prepared.rows = kept
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let group = &identities[root(&mut parents, i)];
            let key = sha256(format!("{seed}|split|{group}").as_bytes());
            let ratio = f64::from(u32::from_be_bytes(key.as_bytes()[..4].try_into().unwrap()))
                / 4294967296.;
            Grouped {
                row,
                split: if ratio < 0.057 {
                    2
                } else if ratio < 0.143 {
                    1
                } else {
                    0
                },
                digest: sha256(group.as_bytes()),
            }
        })
        .collect();
    prepared.stats = json!({"input":input,"exact_duplicates":duplicate,"near_duplicate_links":near,"pii":flags,
        "license_missing":missing,"license_not_allowed":disallowed});
    prepared.synthetic &= input > 0;
    Ok(prepared)
}

fn validated_encoding(
    tokens: &Value,
    binding: &Value,
    max: usize,
) -> ApiResult<Option<Sha256Digest>> {
    let contract = &tokens["tokenizer_contract"];
    if binding.is_null() && contract.is_null() && tokens["tokenizer_contract_sha256"].is_null() {
        return Ok(None);
    }
    let hash = digest_json(contract)?;
    if binding.is_null()
        || contract["version"]
            != binding
                .get("version")
                .cloned()
                .unwrap_or_else(|| json!("kvalah-tokenization/1"))
        || !matches!(
            contract["version"].as_str(),
            Some("kvalah-tokenization/1" | "kvalah-tokenization/2")
        )
        || contract["backend"] != binding["backend"]
        || contract["model"]["revision"] != binding["revision"]
        || contract["model"]["files_digest"] != binding["files_digest"]
        || contract["max_length"] != max
        || contract["tokenizer_hash"] != tokens["tokenizer_hash"]
        || contract["chat_template_hash"] != tokens["chat_template_hash"]
        || contract["options"] != tokens["tokenizer_options"]
        || tokens["tokenizer_contract_sha256"] != json!(hash)
    {
        return Err(domain(
            ErrorCode::TokenMismatch,
            "Tokenizer contract mismatch",
        ));
    }
    Ok(Some(hash))
}

fn assemble_dataset(
    prepared: Prepared,
    tokens: Value,
    labels: Value,
) -> ApiResult<AssembledDataset> {
    let mut expected = prepared
        .rows
        .into_iter()
        .map(|r| {
            (
                r.row["id"].as_str().unwrap().to_owned(),
                (r.split, r.digest),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let max = labels["max_length"].as_u64().ok_or_else(invalid)? as usize;
    let binding = &labels["tokenizer_identity"];
    let digest = validated_encoding(&tokens, binding, max)?;
    let mut grouped: [Vec<Value>; 3] = [vec![], vec![], vec![]];
    let mut excluded = prepared.excluded;
    for row in tokens["excluded"].as_array().ok_or_else(invalid)? {
        if let Some(id) = row["id"].as_str() {
            expected.remove(id);
        }
        excluded.push(json!({"id":row["id"],"reason":row["reason"]}));
    }
    for row in tokens["rows"].as_array().ok_or_else(invalid)? {
        let id = row["id"].as_str().ok_or_else(invalid)?;
        let (split, group) = expected.remove(id).ok_or_else(|| {
            domain(
                ErrorCode::DatasetInvalid,
                "Tokenizer returned an unknown or repeated row",
            )
        })?;
        let parsed: TrainRow = serde_json::from_value(row.clone()).map_err(|_| {
            domain(
                ErrorCode::DatasetInvalid,
                "Tokenizer returned invalid IDs or mask",
            )
        })?;
        if parsed.supervised(max).is_err() {
            excluded.push(json!({"id":id,"reason":"mask_invalid"}));
            continue;
        }
        grouped[split].push(json!({"id":id,"group_digest":group,"input_ids":parsed.input_ids,"target_mask":row["target_mask"]}));
    }
    if !expected.is_empty() {
        return Err(domain(
            ErrorCode::DatasetInvalid,
            "Tokenizer omitted dataset rows",
        ));
    }
    let mut shards = BTreeMap::new();
    let mut refs = json!({});
    let mut totals = json!({});
    let mut counts = json!({});
    let mut fingerprints = json!({});
    let mut group_counts = json!({});
    let mut group_hashes = json!({});
    for (split, rows) in SPLITS.into_iter().zip(grouped.iter_mut()) {
        rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        let groups = rows
            .iter()
            .filter_map(|r| r["group_digest"].as_str())
            .collect::<BTreeSet<_>>();
        group_counts[split] = json!(groups.len());
        group_hashes[split] = json!(digest_json(&json!(groups))?);
        fingerprints[split] = json!(digest_json(&json!(
            rows.iter().map(|r| &r["id"]).collect::<Vec<_>>()
        ))?);
        counts[split] = json!(rows.len());
        let processed = rows
            .iter()
            .filter_map(|r| r["input_ids"].as_array())
            .map(Vec::len)
            .sum::<usize>();
        let supervised = rows
            .iter()
            .filter_map(|r| r["target_mask"].as_array())
            .flat_map(|a| a.iter().skip(1))
            .filter(|x| **x == 1 || **x == true)
            .count();
        totals[split] = json!({"processed":processed,"supervised":supervised});
        let mut list = Vec::new();
        for (i, chunk) in rows.chunks(64).enumerate() {
            let mut body = json!({"dataset_id":labels["dataset_id"],"revision":labels["revision"],"split":split,"index":i,"rows":chunk});
            if let Some(hash) = digest {
                body["tokenizer_contract_sha256"] = json!(hash);
            }
            let bytes = canonical(&body)?;
            let sha = sha256(&bytes);
            shards.insert(*sha.as_bytes(), bytes);
            list.push(json!({"sha256":sha,"rows":chunk.len()}));
        }
        refs[split] = json!(list);
    }
    let mut excluded_counts = BTreeMap::new();
    for item in &excluded {
        let key = item["reason"]
            .as_str()
            .unwrap_or("unknown")
            .split(':')
            .next()
            .unwrap_or("unknown");
        *excluded_counts.entry(key.to_owned()).or_insert(0) += 1;
    }
    let synthetic = prepared.synthetic;
    let research = [("train", 3000), ("validation", 300), ("test", 200)]
        .iter()
        .all(|(split, min)| counts[split].as_u64().unwrap_or_default() >= *min);
    let source = if labels["source"].is_null() {
        prepared.sources.into_iter().collect::<Vec<_>>().join(", ")
    } else {
        labels["source"].as_str().ok_or_else(invalid)?.into()
    };
    let mut manifest = json!({"dataset_id":labels["dataset_id"],"revision":labels["revision"],"license":prepared.licenses.into_iter().collect::<Vec<_>>().join(" AND "),
        "source":source,"provenance":labels["provenance"],"preprocessing_version":"kc2-dataset-2","profile_id":labels["profile_id"],"max_length":max,
        "tokenizer_hash":tokens["tokenizer_hash"],"chat_template_hash":tokens["chat_template_hash"],"tokenizer_options":tokens["tokenizer_options"],
        "split_seed":labels["seed"],"split_counts":counts,"tokens_by_split":totals,"shards":refs,"split_fingerprint":digest_json(&fingerprints)?,
        "excluded_by_reason":excluded_counts,"stats":prepared.stats,"synthetic":synthetic,"status":if research{"RESEARCH_SIZE"}else{"SMOKE_ONLY"},
        "group_audit":{"version":1,"counts":group_counts,"fingerprints":group_hashes}});
    if let Some(hash) = digest {
        manifest["tokenizer_contract"] = tokens["tokenizer_contract"].clone();
        manifest["tokenizer_contract_sha256"] = json!(hash);
    }
    Ok(AssembledDataset {
        manifest,
        shards,
        rejected: prepared.rejected,
        excluded: excluded.into_iter().take(200).collect(),
    })
}

pub(super) async fn import(
    app: &App,
    prefs: &Preferences,
    coordinator: &Coordinator,
    input: Value,
) -> ApiResult<Value> {
    let request: Request = decode(input)?;
    let max = request.max_length.unwrap_or(256);
    let seed = request.seed.unwrap_or(1);
    if !matches!(max, 256 | 512) || seed > u32::MAX.into() {
        return Err(invalid());
    }
    let runtime = prefs.setup.runtime.as_ref().ok_or_else(|| {
        domain(
            ErrorCode::RuntimeRequired,
            "Verify the tokenizer runtime first",
        )
    })?;
    let model = prefs
        .setup
        .model
        .as_ref()
        .filter(|m| m.architecture_ok)
        .ok_or_else(|| {
            domain(
                ErrorCode::ModelRequired,
                "Select the model containing the tokenizer",
            )
        })?;
    let file = if request.fixture {
        app.public
            .parent()
            .ok_or_else(unavailable)?
            .join("compute/fixtures/smoke-sft-v1.jsonl")
    } else {
        request.file.ok_or_else(invalid)?
    };
    let file_id = if request.fixture {
        "smoke-sft-v1".into()
    } else {
        let name = file
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("dataset")
            .to_ascii_lowercase();
        let name = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "._-".contains(c) {
                    c
                } else {
                    '-'
                }
            })
            .collect::<String>();
        let name = name
            .trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
            .chars()
            .take(64)
            .collect::<String>();
        if name.is_empty() {
            "dataset".into()
        } else {
            name
        }
    };
    let prepared = tokio::task::spawn_blocking(move || prepare(&read_file(&file, 64 << 20)?, seed))
        .await
        .map_err(|_| unavailable())??;
    if prepared.rows.is_empty() {
        return Err(domain(
            ErrorCode::DatasetInvalid,
            "No valid licensed rows remain",
        ));
    }
    let mut input = json!({"rows":prepared.rows.iter().map(|r|json!({"id":r.row["id"],"messages":r.row["messages"]})).collect::<Vec<_>>()});
    let context = LocalContext::new(&app.compute, app, prefs)?;
    let config = context.config(runtime.python.clone())?;
    let encoding = if let Some(revision) = model.pinned["source_revision"].as_str() {
        let identity = json!({"version":"kvalah-tokenization/2","revision":revision,"files_digest":model.files_digest,
            "backend":if model.file_list.iter().any(|f|f["path"]=="tekken.json"){"mistral_common"}else{"transformers_fast"}});
        input["tokenizer_identity"] = identity.clone();
        identity
    } else {
        Value::Null
    };
    let model = model.model_dir.clone();
    let labels = json!({"tokenizer_identity":encoding,"dataset_id":request.dataset_id.unwrap_or(file_id),"revision":request.revision.unwrap_or("1".into()),"profile_id":prefs.setup.profile_id,
        "max_length":max,"seed":seed,"source":if request.fixture{Some("Kvalah synthetic smoke fixture (CC0-1.0)".into())}else{request.source},
        "provenance":if request.fixture{"bundled synthetic fixture compute/fixtures/smoke-sft-v1.jsonl".into()}
            else{request.provenance.unwrap_or("imported by coordinator administrator from a local JSONL file".into())}});
    let AssembledDataset {
        manifest,
        shards,
        rejected,
        excluded,
    } = preparation::run_local(
        context,
        config,
        Workload::ModelLoading,
        true,
        app.shutdown.child_token(),
        move |sidecar, gov, started, stop| {
            let directory = kvalah_platform::private_tempdir().map_err(|_| unavailable())?;
            std::fs::write(
                directory.path().join("rows.json"),
                serde_json::to_vec(&input).map_err(|_| invalid())?,
            )
            .map_err(|_| unavailable())?;
            let request = sidecar
                .begin_local_tokenize(directory.path(), &model, max)
                .map_err(|_| unavailable())?;
            preparation::wait(sidecar, request, stop, |_| {
                preparation::verify_policy(
                    gov,
                    preparation::moment(started),
                    kvalah_governor::Phase::Preflight,
                )
            })?;
            let bytes = read_file(&directory.path().join("tokenized.json"), 256 << 20)?;
            let tokens = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            assemble_dataset(prepared, tokens, labels)
        },
    )
    .await?;
    let mut result = coordinator
        .desktop_register_dataset(manifest, shards)
        .await
        .map_err(bridge_error)?;
    result["rejected_lines"] = json!(rejected);
    result["excluded"] = json!(excluded);
    Ok(result)
}
