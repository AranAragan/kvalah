use crate::Failure;
use serde::{Deserialize, Serialize};

/// A connected peer can report a reachable service without a usable model.
/// Accept only the bounded, public portion of a verified provider response.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Observation {
    models: Vec<String>,
    backend: String,
    runtime_verified: bool,
    tasks_shared: bool,
}

impl Observation {
    pub fn checked(mut self) -> Result<Self, Failure> {
        if !matches!(self.backend.as_str(), "openai" | "ollama")
            || self.models.len() > 4096
            || self
                .models
                .iter()
                .any(|m| m.is_empty() || m.len() > 512 || m.chars().any(char::is_control))
        {
            return Err(Failure::InvalidModelRequest);
        }
        if !self.tasks_shared || !self.runtime_verified {
            self.models.clear();
        }
        Ok(self)
    }
}
