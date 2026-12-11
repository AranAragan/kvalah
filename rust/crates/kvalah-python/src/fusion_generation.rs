//! Bounded request contract for the synthetic CPU composition runtime.
use crate::Error;
use kvalah_core::Sha256Digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, fs, path::Path};

pub const MAX_WEIGHT_BYTES: u64 = 1 << 20;
const MAX_MODEL_BYTES: u64 = 16 << 20;
const MAX_MODEL_LAYERS: u64 = 4;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FusionExpert {
    pub key: String,
    pub layers: Vec<u64>,
    pub rank: u64,
    pub alpha: f64,
    pub sha256: Sha256Digest,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
pub enum FusionRouting {
    Uniform { top_k: u64 },
    Token { top_k: u64, sha256: Sha256Digest },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FusionLoop {
    pub start: u64,
    pub end: u64,
    pub passes: u64,
    pub sha256: Option<Sha256Digest>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FusionRole {
    System,
    User,
    Assistant,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FusionMessage {
    pub role: FusionRole,
    pub content: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FusionGeneration {
    pub model_files_digest: Sha256Digest,
    pub experts: Vec<FusionExpert>,
    pub router: FusionRouting,
    #[serde(rename = "loop")]
    pub loop_config: FusionLoop,
    pub messages: Vec<FusionMessage>,
    pub max_new_tokens: u64,
    pub max_length: u64,
    pub use_cache: bool,
    pub stream: bool,
}

fn invalid() -> Error {
    Error::new("INVALID_SCHEMA")
}

// The configured directory is trusted locally. Bounds still keep an accidental
// full-size installation outside this synthetic CPU entry point.
fn small_model(model: &Path) -> Result<Value, Error> {
    let mut size = 0_u64;
    for entry in fs::read_dir(model).map_err(|_| invalid())? {
        let entry = entry.map_err(|_| invalid())?;
        if !matches!(
            entry.file_name().to_str(),
            Some(
                "config.json"
                    | "generation_config.json"
                    | "model.safetensors"
                    | "tokenizer.json"
                    | "tokenizer_config.json"
                    | "special_tokens_map.json"
                    | "chat_template.jinja"
            )
        ) {
            return Err(invalid());
        }
        let metadata = entry.metadata().map_err(|_| invalid())?;
        if !metadata.is_file() || !entry.file_type().map_err(|_| invalid())?.is_file() {
            return Err(invalid());
        }
        size = size
            .checked_add(metadata.len())
            .filter(|n| *n <= MAX_MODEL_BYTES)
            .ok_or_else(invalid)?;
    }
    let config = fs::read(model.join("config.json")).map_err(|_| invalid())?;
    let config: Value = serde_json::from_slice(&config).map_err(|_| invalid())?;
    let bounded = |name: &str, max| {
        config[name]
            .as_u64()
            .is_some_and(|n| (1..=max).contains(&n))
    };
    if config["model_type"] != "mistral"
        || !config["quantization_config"].is_null()
        || !config["auto_map"].is_null()
        || !bounded("num_hidden_layers", MAX_MODEL_LAYERS)
        || !bounded("hidden_size", 128)
        || !bounded("head_dim", 64)
        || !bounded("num_attention_heads", 8)
        || !bounded("num_key_value_heads", 8)
        || !bounded("intermediate_size", 256)
        || !bounded("vocab_size", 8192)
        || !bounded("max_position_embeddings", 2048)
    {
        return Err(invalid());
    }
    Ok(config)
}

fn weight(directory: &Path, name: &str, sha256: Sha256Digest) -> Result<Value, Error> {
    let file = directory.join(name);
    let metadata = file
        .symlink_metadata()
        .map_err(|_| Error::new("FORBIDDEN"))?;
    if !metadata.is_file() || !(1..=MAX_WEIGHT_BYTES).contains(&metadata.len()) {
        return Err(Error::new("FORBIDDEN"));
    }
    let digest = kvalah_protocol::hash::sha256_file(&file).map_err(|_| Error::new("FORBIDDEN"))?;
    if digest != sha256 {
        return Err(Error::new("HASH_MISMATCH"));
    }
    Ok(json!({"file":file,"sha256":sha256}))
}

impl FusionGeneration {
    pub(crate) fn frame(&self, model: &Path, directory: &Path) -> Result<(Value, u64), Error> {
        let config = small_model(model)?;
        let layers = config["num_hidden_layers"].as_u64().ok_or_else(invalid)?;
        let top_k = match self.router {
            FusionRouting::Uniform { top_k } | FusionRouting::Token { top_k, .. } => top_k,
        };
        let loop_ = &self.loop_config;
        if !(1..=4).contains(&self.experts.len())
            || !matches!(top_k, 1 | 2 | 4)
            || top_k > self.experts.len() as u64
            || loop_.start > loop_.end
            || loop_.end > layers
            || !(1..=4).contains(&loop_.passes)
            || (loop_.passes > 1 && loop_.start == loop_.end)
            || (loop_.passes > 1) != loop_.sha256.is_some()
            || !(1..=64).contains(&self.max_new_tokens)
            || !(2..=256).contains(&self.max_length)
            || self.max_length
                > config["max_position_embeddings"]
                    .as_u64()
                    .ok_or_else(invalid)?
            || !(1..=16).contains(&self.messages.len())
            || !matches!(
                self.messages.last().map(|turn| &turn.role),
                Some(FusionRole::User)
            )
            || self
                .messages
                .iter()
                .map(|turn| turn.content.len())
                .sum::<usize>()
                > 8192
        {
            return Err(invalid());
        }
        for (i, turn) in self.messages.iter().enumerate() {
            if (i != 0 && matches!(turn.role, FusionRole::System)) || turn.content.trim().is_empty()
            {
                return Err(invalid());
            }
        }
        let mut names = BTreeSet::new();
        let mut experts = Vec::with_capacity(self.experts.len());
        for (index, e) in self.experts.iter().enumerate() {
            if e.key.len() > 48
                || !e.key.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                || !e
                    .key
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
                || matches!(e.key.as_str(), "constructor" | "prototype")
                || !names.insert(e.key.as_str())
                || e.layers.is_empty()
                || e.layers.iter().any(|i| *i >= layers)
                || e.layers.windows(2).any(|w| w[0] >= w[1])
                || !(1..=16).contains(&e.rank)
                || !e.alpha.is_finite()
                || e.alpha <= 0.0
                || e.alpha > 1024.0
            {
                return Err(invalid());
            }
            let file = weight(directory, &format!("expert-{index}.safetensors"), e.sha256)?;
            experts.push(
                json!({"spec":{"kind":"ffa-lora","key":e.key,"layers":e.layers,
                                      "rank":e.rank,"alpha":e.alpha},
                                "checkpoint":file["file"],"sha256":e.sha256}),
            );
        }
        let router_weights = match self.router {
            FusionRouting::Uniform { .. } => None,
            FusionRouting::Token { sha256, .. } => {
                Some(weight(directory, "router.safetensors", sha256)?)
            }
        };
        let loop_weights = loop_
            .sha256
            .map(|sha| weight(directory, "loop.safetensors", sha))
            .transpose()?;
        let steps = self.experts.len() as u64 + self.max_new_tokens;
        Ok((
            json!({"backend":"torch-cpu-test","model_files_digest":self.model_files_digest,
                   "paths":{"model_dir":model},"experts":experts,"router":self.router,"loop":loop_,
                   "router_weights":router_weights,"loop_weights":loop_weights,"messages":self.messages,
                   "max_length":self.max_length,"max_new_tokens":self.max_new_tokens,"use_cache":self.use_cache,
                   "stream":self.stream}),
            steps,
        ))
    }
}
