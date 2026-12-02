use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{Error, Result};

const READ_TOOLS: [&str; 5] = [
    "read_file",
    "search_code",
    "find_files",
    "outline_file",
    "list_files",
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Step {
    step: u8,
    max_steps: u8,
    reason: String,
    content: String,
    calls: Vec<Value>,
    names: Vec<String>,
}
impl Step {
    pub fn decide(self) -> Result<Value> {
        if self.max_steps > 32
            || self.step > self.max_steps
            || self.names.iter().any(|n| !READ_TOOLS.contains(&n.as_str()))
        {
            return Err(Error::other("invalid subagent budget or tools"));
        }
        if self.step == self.max_steps || self.calls.is_empty() || self.reason == "length" {
            let text = self.content.trim();
            return Ok(json!({"done":true,"text":if text.is_empty(){"(no answer)"}else{text}}));
        }
        let mut calls = Vec::new();
        let mut permitted = Vec::new();
        for (i, c) in self.calls.into_iter().take(4).enumerate() {
            let f = &c["function"];
            let name = f["name"].as_str().unwrap_or("");
            let id = c["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("sub_{}_{}", self.step, i));
            let arguments = match &f["arguments"] {
                Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
                v if v.is_object() || v.is_array() => v.clone(),
                _ => json!({}),
            };
            calls.push(json!({"id":id,"function":{"name":name,"arguments":arguments}}));
            permitted.push(READ_TOOLS.contains(&name) && self.names.iter().any(|n| n == name));
        }
        Ok(json!({"done":false,"calls":calls,"permitted":permitted}))
    }
}
