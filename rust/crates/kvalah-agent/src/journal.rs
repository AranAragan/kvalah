use serde::Deserialize;
use serde_json::{Value, json};

/// Retains unknown fields on older entries when a chat is reopened by Node.
#[derive(Deserialize)]
pub struct Journal {
    pub memory: Vec<Value>,
    pub epoch: u64,
}

impl Journal {
    pub fn blocked(&self, key: &str) -> bool {
        self.memory.iter().any(|entry| {
            entry["key"] == key
                && entry["epoch"].as_u64() == Some(self.epoch)
                && entry["failed"] == true
                && entry["count"].as_u64().unwrap_or(0) >= 2
        })
    }

    pub fn record(mut self, outcome: Outcome) -> Value {
        let previous = self.memory.iter().find(|entry| entry["key"] == outcome.key);
        let failed = outcome.failed;
        let count = if failed {
            previous
                .filter(|entry| entry["epoch"] == self.epoch && entry["failed"] == true)
                .and_then(|entry| entry["count"].as_u64())
                .unwrap_or(0)
                .saturating_add(1)
        } else {
            0
        };
        self.memory.retain(|entry| entry["key"] != outcome.key);
        let mut entry = json!({
            "key": outcome.key, "args": outcome.args, "cwd": outcome.cwd,
            "failed": failed, "count": count, "epoch": self.epoch,
            "time": outcome.time, "result": outcome.result
        });
        if let Some(name) = outcome.name {
            entry["name"] = Value::String(name);
        }
        self.memory.push(entry);
        let discard = self.memory.len().saturating_sub(32);
        self.memory.drain(..discard);
        let mut update = json!({"taskMemory": self.memory});
        if !failed && outcome.changed {
            update["taskEpoch"] = self.epoch.saturating_add(1).into();
        }
        update
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    key: String,
    name: Option<String>,
    args: String,
    cwd: String,
    failed: bool,
    changed: bool,
    time: u64,
    result: String,
}
