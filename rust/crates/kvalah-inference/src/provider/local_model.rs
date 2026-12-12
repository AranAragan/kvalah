use super::{Kind, Provider, payload};
use crate::Failure;
use serde_json::{Value, json};

#[derive(Clone, Debug)]
pub struct LocalModelLimits {
    pub context_tokens: Option<u32>,
    pub llama_tokenizer: bool,
    pub catalog_digest: Option<String>,
}

fn positive_tokens(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0)
}

fn remote_model(entry: &Value) -> bool {
    ["remote_host", "remote_model"].iter().any(|field| {
        entry
            .get(field)
            .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
    })
}

impl Provider {
    pub async fn local_model_limits(&self, model: &str) -> Result<LocalModelLimits, Failure> {
        let model_name = model.trim().to_ascii_lowercase();
        if !self.local_only || model_name.ends_with("-cloud") || model_name.ends_with(":cloud") {
            return Err(Failure::InvalidSettings);
        }
        if self.kind == Kind::Ollama {
            let catalog = self.probe("/api/tags", None).await?;
            let tagged = (!model.contains(':')).then(|| format!("{model}:latest"));
            let local_entry = catalog["models"]
                .as_array()
                .and_then(|entries| {
                    entries.iter().find(|entry| {
                        [entry["name"].as_str(), entry["model"].as_str()]
                            .into_iter()
                            .flatten()
                            .any(|name| name == model || Some(name) == tagged.as_deref())
                    })
                })
                .ok_or(Failure::ModelProviderError)?;
            if remote_model(local_entry) {
                return Err(Failure::InvalidSettings);
            }
            let info = self
                .probe("/api/show", Some(json!({"model":model})))
                .await?;
            if remote_model(&info) {
                return Err(Failure::InvalidSettings);
            }
            let context_tokens = info["model_info"].as_object().and_then(|metadata| {
                metadata
                    .iter()
                    .filter(|(key, _)| key.ends_with(".context_length"))
                    .filter_map(|(_, value)| positive_tokens(value))
                    .min()
            });
            return Ok(LocalModelLimits {
                context_tokens,
                llama_tokenizer: false,
                catalog_digest: local_entry["digest"]
                    .as_str()
                    .map(|digest| digest.strip_prefix("sha256:").unwrap_or(digest))
                    .filter(|digest| {
                        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                    .map(str::to_ascii_lowercase),
            });
        }

        let root = self.base.trim_end_matches("/v1");
        match self.probe_at(root, "/props", None, None).await {
            Ok(props) => {
                if let Some(tokens) =
                    positive_tokens(&props["default_generation_settings"]["n_ctx"])
                        .or_else(|| positive_tokens(&props["n_ctx"]))
                {
                    return Ok(LocalModelLimits {
                        context_tokens: Some(tokens),
                        llama_tokenizer: true,
                        catalog_digest: None,
                    });
                }
            }
            Err(Failure::ModelProviderError) => {}
            Err(other) => return Err(other),
        }
        let encoded: String = url::form_urlencoded::byte_serialize(model.as_bytes()).collect();
        let endpoint = format!("/api/v0/models/{encoded}");
        let context_tokens = match self.probe_at(root, &endpoint, None, None).await {
            Ok(info) => positive_tokens(&info["loaded_context_length"]),
            Err(Failure::ModelProviderError) => None,
            Err(other) => return Err(other),
        };
        Ok(LocalModelLimits {
            context_tokens,
            llama_tokenizer: false,
            catalog_digest: None,
        })
    }

    /// Counts the provider's templated prompt with its own tokenizer. The
    /// caller still reserves context for output, schema and template variance.
    pub async fn count_local_llama_prompt(&self, request: &Value) -> Result<usize, Failure> {
        if !self.local_only || self.kind != Kind::Openai {
            return Err(Failure::InvalidSettings);
        }
        let mut input = payload(self.kind, request)?;
        input["add_generation_prompt"] = json!(true);
        let root = self.base.trim_end_matches("/v1");
        let templated = self
            .probe_at(root, "/apply-template", Some(input), None)
            .await?;
        let prompt = templated["prompt"]
            .as_str()
            .filter(|p| !p.is_empty() && p.len() <= 1024 * 1024)
            .ok_or(Failure::ModelProviderError)?;
        let tokenized = self
            .probe_at(
                root,
                "/tokenize",
                Some(json!({
                    "content":prompt, "add_special":true, "parse_special":true,
                })),
                None,
            )
            .await?;
        let tokens = tokenized["tokens"]
            .as_array()
            .filter(|tokens| !tokens.is_empty() && tokens.iter().all(|id| id.as_u64().is_some()))
            .ok_or(Failure::ModelProviderError)?;
        Ok(tokens.len())
    }
}
