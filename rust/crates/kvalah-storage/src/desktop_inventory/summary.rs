use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, Error, Result};

use super::ENTRY_LIMIT;

const CATEGORIES: [&str; 12] = [
    "models",
    "datasets",
    "checkpoints",
    "adapters",
    "cas",
    "cache",
    "outbox",
    "temporary",
    "inflight",
    "runtime",
    "app",
    "shared",
];
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Entry {
    compute: bool,
    section: String,
    place: String,
    indexed: Option<String>,
    size: String,
    allocation: Option<String>,
    link: Option<String>,
}
impl Entry {
    pub(super) fn measured(
        relative: &std::path::Path,
        indexed: Option<&str>,
        size: u64,
        allocation: Option<u64>,
        link: Option<(u64, u64)>,
    ) -> Self {
        let mut path = relative.iter();
        let compute = path.next().is_some_and(|s| s == "compute-v2");
        let mut component = || {
            path.next()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_owned()
        };
        Self {
            compute,
            section: component(),
            place: component(),
            indexed: indexed.map(str::to_owned),
            size: size.to_string(),
            allocation: allocation.map(|n| n.to_string()),
            link: link.map(|(dev, ino)| format!("{dev}:{ino}")),
        }
    }

    fn category(&self) -> usize {
        if !self.compute {
            return 10;
        }
        match (self.section.as_str(), self.place.as_str()) {
            ("models", _) => 0,
            ("wheels" | "runtimes", _) => 9,
            ("coordinator", "work") | ("worker", "tasks") => 7,
            (s, _) if s.starts_with("export-") => 7,
            ("coordinator", "uploads" | "transfers") | ("fusion", "uploads") => 8,
            ("worker", "outbox") => 6,
            ("worker", "cache-v1" | "fusion-cache") => 5,
            ("coordinator", "cas") | ("fusion", "weights" | "artifacts") => {
                match self.indexed.as_deref() {
                    Some("datasets") => 1,
                    Some("checkpoints") => 2,
                    Some("adapters") => 3,
                    _ => 4,
                }
            }
            _ => 10,
        }
    }
}
#[derive(Default, Copy, Clone)]
struct Group {
    files: u64,
    logical: u128,
    physical: u128,
    unknown: bool,
}
fn bytes(value: &str) -> Result<u128> {
    value.parse::<u64>().map(u128::from).map_err(Error::other)
}
pub(super) fn exact(value: u128) -> Option<u64> {
    (value < 1 << 53).then_some(value as u64)
}
pub fn summarize(
    entries: Vec<Entry>,
    complete: bool,
    index_complete: bool,
    used: Option<u64>,
) -> io::Result<Value> {
    if entries.len() > ENTRY_LIMIT {
        return Err(Error::other("inventory limit"));
    }
    let mut groups = [Group::default(); 12];
    let mut links: HashMap<String, (usize, u128)> = HashMap::new();
    for e in entries {
        let i = e.category();
        groups[i].files += 1;
        groups[i].logical += bytes(&e.size)?;
        let Some(allocation) = e.allocation else {
            groups[i].unknown = true;
            continue;
        };
        let n = bytes(&allocation)?;
        match e.link {
            None => groups[i].physical += n,
            Some(k) => match links.entry(k) {
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert((i, n));
                    groups[i].physical += n;
                }
                std::collections::hash_map::Entry::Occupied(mut o) => {
                    let (prior, n) = *o.get();
                    if prior != i && prior != 11 {
                        groups[prior].physical -= n;
                        groups[11].physical += n;
                        groups[11].files += 1;
                        o.insert((11, n));
                    }
                }
            },
        }
    }
    let rows: Vec<_> = groups
        .iter()
        .enumerate()
        .map(|(i, g)| {
            let known = complete && (index_complete || !(1..=4).contains(&i));
            json!({"id":CATEGORIES[i],"files":known.then_some(g.files),
            "logical_bytes":known.then(||exact(g.logical)).flatten(),
            "allocated_bytes":(known&&!g.unknown).then(||exact(g.physical)).flatten()})
        })
        .collect();
    let allocated = (complete && groups.iter().all(|g| !g.unknown))
        .then(|| exact(groups.iter().map(|g| g.physical).sum()))
        .flatten();
    Ok(json!({"groups":rows,"app_allocated_bytes":allocated,
        "unclassified_used_bytes":allocated.and_then(|n|used.and_then(|v|v.checked_sub(n)))}))
}
