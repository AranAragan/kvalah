use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const MAX_ENTRIES: usize = 8;
const MAX_ENTRY_BYTES: usize = 64 * 1024;
const TTL: Duration = Duration::from_secs(60);

struct Entry {
    key: [u8; 32],
    value: Value,
    stored: Instant,
}

/// Opt-in memory-only cache. Keys and results do not survive a Desktop restart.
#[derive(Default)]
pub(super) struct DraftCache {
    entries: VecDeque<Entry>,
}

impl DraftCache {
    pub(super) fn get(&mut self, key: [u8; 32], now: Instant) -> Option<Value> {
        self.prune(now);
        let position = self.entries.iter().position(|entry| entry.key == key)?;
        let entry = self.entries.remove(position)?;
        let mut reply = entry.value.clone();
        self.entries.push_back(entry);
        reply["cache"] = json!({"hit":true,"storage":"memory"});
        reply["localTokens"] = json!({"input":0,"output":0,"calls":0});
        reply["providerCalls"] = json!([]);
        Some(reply)
    }

    pub(super) fn put(&mut self, key: [u8; 32], value: &Value, now: Instant) {
        let eligible = value["coverage"]["complete"] == true
            && value["checks"]["warnings"]
                .as_array()
                .is_some_and(Vec::is_empty)
            && value["findings"].as_array().is_some_and(|findings| {
                !findings.is_empty()
                    && findings.iter().all(|item| {
                        item["quoteVerified"] == true
                            && item["ambiguous"] == false
                            && item["line"].is_u64()
                    })
            });
        if !eligible
            || serde_json::to_vec(value).map_or(true, |bytes| bytes.len() > MAX_ENTRY_BYTES)
        {
            return;
        }
        self.prune(now);
        self.entries.retain(|entry| entry.key != key);
        if self.entries.len() == MAX_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry {
            key,
            value: value.clone(),
            stored: now,
        });
    }

    fn prune(&mut self, now: Instant) {
        self.entries
            .retain(|entry| now.duration_since(entry.stored) < TTL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_eviction_expiry_and_verification_are_bounded() {
        let start = Instant::now();
        let mut cache = DraftCache::default();
        let mut result = json!({"findings":[{"quoteVerified":true,"ambiguous":false,"line":2}],
            "coverage":{"complete":true},"checks":{"warnings":[]}});
        for key in 0..MAX_ENTRIES as u8 {
            cache.put([key; 32], &result, start);
        }
        assert_eq!(
            cache.get([0; 32], start).unwrap()["localTokens"]["calls"],
            0
        );
        cache.put([42; 32], &result, start);
        assert!(cache.get([1; 32], start).is_none());
        assert!(cache.get([0; 32], start).is_some());
        assert!(cache.get([42; 32], start + TTL).is_none());
        result["findings"][0]["ambiguous"] = json!(true);
        cache.put([9; 32], &result, start);
        assert!(cache.get([9; 32], start).is_none());
    }
}
