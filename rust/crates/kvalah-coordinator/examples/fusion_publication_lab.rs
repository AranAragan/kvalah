//! Seeds a disposable development profile with a signed synthetic publication.
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{
    Signer, SigningKey,
    pkcs8::{DecodePrivateKey, EncodePublicKey},
};
use kvalah_core::{Sha256Digest, Timestamp, TrainCursor};
use kvalah_fusion::{
    composition::{
        CompositionRegistry, ExpertRef, ExpertScore, Loop, Recipe, Router, Routing, Scores,
    },
    evaluation::{Split, ValidationScore, quality_gate},
    registry::{Append, Base, Registry, Status},
    round::QualityRule,
};
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    hash::sha256,
};
use kvalah_security::PublicIdentity;
use kvalah_storage::{Artifact, Backend, Profile, Storage};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Cursor, Read},
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    signer: String,
    model_sha256: Sha256Digest,
    tokenizer_sha256: Sha256Digest,
    architecture_sha256: Sha256Digest,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [data, fixtures, tail @ ..] = args.as_slice() else {
        return Err(
            "expected a temporary Desktop lab directory and synthetic weights directory".into(),
        );
    };
    if !data.is_absolute() || fs::read(data.join(".kvalah-desktop-lab"))? != b"kvalah-desktop-lab/1"
    {
        return Err("a marked isolated profile is mandatory".into());
    }
    let mut bytes = Vec::new();
    io::stdin().take(4096).read_to_end(&mut bytes)?;
    if let [mode] = tail
        && mode == Path::new("--assess-fixture")
    {
        return assess_fixture(data, serde_json::from_slice(&bytes)?).await;
    }
    if !tail.is_empty() {
        return Err("unknown synthetic publication fixture mode".into());
    }
    let input: Input = serde_json::from_slice(&bytes)?;
    let signing = SigningKey::from_pkcs8_der(&STANDARD.decode(input.signer)?)?;
    let public = PublicIdentity::from_spki_b64(
        &STANDARD.encode(signing.verifying_key().to_public_key_der()?.as_bytes()),
    )?;
    let profile = Profile::create(&data.join("compute-rust-lab"), Backend::Rust)?;
    let storage = Storage::open(profile, "rust07-fusion-publication-fixture", 16)?;
    let registry = Registry::new(storage.clone());
    let compositions = CompositionRegistry::new(storage.clone());
    let at = Timestamp::try_from(1000)?;
    let train = sha256(b"synthetic train");
    let validation = sha256(b"synthetic validation");
    let base = Base {
        revision: "synthetic-tiny-mistral".into(),
        backbone_sha256: input.model_sha256,
        tokenizer_sha256: input.tokenizer_sha256,
        architecture_sha256: input.architecture_sha256,
        layers: 2,
        width: 64,
        parameters: 16_384,
    };
    let rule: QualityRule = serde_json::from_value(
        json!({"require_all_slots":true,"exact_tokens":true,"frozen_tensors":"unchanged",
        "metric":"validation_nll","min_relative_improvement":0.01,"max_relative_perplexity_growth":0.02}),
    )?;
    let score = |nll_sum| ValidationScore {
        split: Split::Validation,
        tokens: 4,
        nll_sum,
    };
    let at_cursor = TrainCursor {
        epoch: 0.try_into()?,
        index: 4.try_into()?,
    };
    let mut refs = Vec::new();
    let mut expert_hashes = Vec::new();
    let mut scores = Vec::new();
    for (i, key) in ["fixture_code", "fixture_math"].into_iter().enumerate() {
        let id = format!("f0000000-0000-4000-a000-{:012}", i + 1);
        let schema = json!([{"name":"layers.0.fusion.A","shape":[4,64],"dtype":"F32"},
                            {"name":"layers.0.fusion.B","shape":[64,4],"dtype":"F32"}]);
        registry
            .register(
                id.clone(),
                serde_json::from_value(json!({"key":key,"name":key,"domain":"synthetic",
           "kind":"ffa-lora","base":base,"layers":[0],"tensors":schema,"license":"MIT",
           "dataset_sha256":train,"rank":4,"alpha":8,"training":{"optimizer":"adamw","lr":0.001,
           "local_steps":4,"grad_accum":1,"clip":1}}))?,
                at,
            )
            .await?;
        registry
            .transition(id.clone(), Status::Created, Status::Provisioning, at)
            .await?;
        let initial = artifact(&fixtures.join(format!("initial-{i}.safetensors")))?;
        registry
            .append_buffer(
                id.clone(),
                initial,
                Append {
                    expected_head: 0,
                    parent_version: None,
                    metrics: Value::Null,
                    at,
                },
            )
            .await?;
        registry
            .transition(id.clone(), Status::Provisioning, Status::Ready, at)
            .await?;
        registry
            .transition(id.clone(), Status::Ready, Status::Training, at)
            .await?;
        let update = artifact(&fixtures.join(format!("expert-{i}.safetensors")))?;
        let hash = sha256(&update);
        let expert = registry
            .append_buffer(
                id.clone(),
                update,
                Append {
                    expected_head: 1,
                    parent_version: Some(1),
                    metrics: Value::Null,
                    at,
                },
            )
            .await?;
        registry
            .transition(id.clone(), Status::Training, Status::Evaluating, at)
            .await?;
        let result = quality_gate(&rule, validation, train, 4, &score(8.0), &score(7.25), &[])?;
        assert!(result.passed());
        registry
            .assess(id.clone(), expert.version, hash, result, at_cursor, at)
            .await?;
        refs.push(ExpertRef {
            id,
            version: expert.version,
        });
        expert_hashes.push(hash);
        scores.push(ExpertScore {
            key: key.into(),
            control_nll: 2.0,
            candidate_nll: 1.9,
        });
    }
    let router = publish_weight(&storage, &fixtures.join("router.safetensors")).await?;
    let gates = publish_weight(&storage, &fixtures.join("loop.safetensors")).await?;
    let recipe = Recipe {
        base,
        experts: refs,
        router: Router {
            mode: Routing::Token,
            top_k: 1,
            sha256: Some(router),
        },
        loop_config: Loop {
            start: 0,
            end: 1,
            passes: 2,
            sha256: Some(gates),
        },
    };
    let candidate = compositions
        .assemble(recipe, at, move |manifest| {
            let input = serde_json::to_vec(manifest).expect("fixture manifest serialization");
            let body = canonical_json(
                &input,
                Limits {
                    input_bytes: 64 * 1024,
                    output_bytes: 64 * 1024,
                    depth: 32,
                    nodes: 8192,
                },
            )?;
            Ok(STANDARD.encode(signing.sign(&body).to_bytes()))
        })
        .await?;
    compositions
        .assess(
            candidate.hash,
            Scores {
                split: Split::Validation,
                dataset_sha256: validation,
                control_nll: 2.0,
                candidate_nll: 1.9,
                experts: scores,
            },
        )
        .await?;
    let publication = compositions.publish(candidate.hash, public, at).await?;
    println!(
        "{}",
        json!({"hash":publication.hash,"router":router,"loop":gates,"experts":expert_hashes})
    );
    Ok(())
}

async fn assess_fixture(data: &Path, hash: Sha256Digest) -> Result<(), Box<dyn std::error::Error>> {
    let profile = Profile::open(&data.join("compute-rust-lab"))?;
    let storage = Storage::open(profile, "rust07-fusion-publication-fixture", 16)?;
    let registry = CompositionRegistry::new(storage);
    let candidate = registry.get(hash).await?;
    let m = &candidate.envelope["manifest"];
    if m["base"]["revision"] != "synthetic-tiny-mistral" {
        return Err("only the synthetic tiny model is supported in this fixture".into());
    }
    let results = m["experts"]
        .as_array()
        .ok_or("missing fixture experts")?
        .iter()
        .map(|expert| {
            let key = expert["key"].as_str().ok_or("missing fixture expert key")?;
            if !matches!(key, "fixture_code" | "fixture_math") {
                return Err("unsupported fixture expert");
            }
            Ok(ExpertScore {
                key: key.to_owned(),
                control_nll: 2.0,
                candidate_nll: 1.9,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let validated = registry
        .assess(
            hash,
            Scores {
                split: Split::Validation,
                dataset_sha256: sha256(b"synthetic validation"),
                control_nll: 2.0,
                candidate_nll: 1.9,
                experts: results,
            },
        )
        .await?;
    println!(
        "{}",
        json!({"hash":validated.hash,"status":validated.status,"synthetic_scores":true})
    );
    Ok(())
}

fn artifact(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take((1 << 20) + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 1 << 20 {
        return Err(io::Error::other("synthetic artifact is too large"));
    }
    Ok(bytes)
}

async fn publish_weight(
    storage: &Storage,
    path: &Path,
) -> Result<Sha256Digest, Box<dyn std::error::Error>> {
    let bytes = artifact(path)?;
    let hash = sha256(&bytes);
    storage
        .publish_fusion(
            Artifact {
                sha256: hash,
                bytes: bytes.len() as u64,
            },
            Cursor::new(bytes),
        )?
        .resolve()
        .await?;
    Ok(hash)
}
