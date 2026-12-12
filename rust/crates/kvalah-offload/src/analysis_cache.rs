use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::scope::Text;
use crate::syntax::Outline;

pub(crate) type CacheKey = [u8; 32];
const POLICY: &[u8] = b"kvalah-analysis/1;tree-sitter-0.26.11;js-0.25.0;ts-0.23.2;secret-filter/1";
const TTL: Duration = Duration::from_secs(120);
const AST_BYTES: usize = 16 * 1024 * 1024;
const GRAPH_BYTES: usize = 8 * 1024 * 1024;
const ENTRY_OVERHEAD: usize = 192;

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
    pub accounted_bytes: usize,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct AnalysisCacheStats {
    pub ast: CacheStats,
    pub graph: CacheStats,
}

pub(crate) struct AnalysisCache {
    ast: Mutex<Memo<Outline>>,
    graph: Mutex<Memo<[u8]>>,
}

struct Entry<T: ?Sized> {
    data: Arc<T>,
    bytes: usize,
    written: Instant,
    order: u64,
}

struct Memo<T: ?Sized> {
    limit: usize,
    capacity: usize,
    ttl: Duration,
    entries: HashMap<CacheKey, Entry<T>>,
    stats: CacheStats,
    order: u64,
    generation: u64,
}

impl<T: ?Sized> Memo<T> {
    fn new(limit: usize, capacity: usize, ttl: Duration) -> Self {
        Self {
            limit,
            capacity,
            ttl,
            entries: HashMap::new(),
            stats: CacheStats::default(),
            order: 0,
            generation: 0,
        }
    }

    fn get(&mut self, key: &CacheKey, now: Instant) -> Option<Arc<T>> {
        if self
            .entries
            .get(key)
            .is_some_and(|item| now.duration_since(item.written) >= self.ttl)
        {
            self.remove(key);
        }
        if let Some(item) = self.entries.get_mut(key) {
            self.stats.hits = self.stats.hits.saturating_add(1);
            self.order += 1;
            item.order = self.order;
            Some(item.data.clone())
        } else {
            self.stats.misses = self.stats.misses.saturating_add(1);
            None
        }
    }

    fn remove(&mut self, key: &CacheKey) {
        if let Some(item) = self.entries.remove(key) {
            self.stats.accounted_bytes -= item.bytes;
        }
    }

    fn prune(&mut self, now: Instant) {
        let mut bytes = 0;
        self.entries.retain(|_, item| {
            if now.duration_since(item.written) >= self.ttl {
                false
            } else {
                bytes += item.bytes;
                true
            }
        });
        self.stats.accounted_bytes = bytes;
    }

    fn insert(&mut self, key: CacheKey, data: Arc<T>, bytes: usize, generation: u64, now: Instant) {
        let bytes = bytes.saturating_add(ENTRY_OVERHEAD);
        if generation != self.generation || bytes > self.capacity / 4 {
            return;
        }
        self.prune(now);
        self.remove(&key);
        while self.entries.len() >= self.limit || self.stats.accounted_bytes + bytes > self.capacity
        {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, item)| item.order) else {
                return;
            };
            let oldest = *oldest.0;
            self.remove(&oldest);
        }
        self.order += 1;
        self.entries.insert(
            key,
            Entry {
                data,
                bytes,
                written: now,
                order: self.order,
            },
        );
        self.stats.accounted_bytes += bytes;
    }

    fn stats(&mut self) -> CacheStats {
        self.prune(Instant::now());
        CacheStats {
            entries: self.entries.len(),
            ..self.stats
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.stats.accounted_bytes = 0;
        self.generation += 1;
    }
}

impl AnalysisCache {
    pub(crate) fn new() -> Self {
        Self {
            ast: Mutex::new(Memo::new(1_024, AST_BYTES, TTL)),
            graph: Mutex::new(Memo::new(16, GRAPH_BYTES, TTL)),
        }
    }

    pub(crate) fn outline(&self, key: &CacheKey) -> (Option<Arc<Outline>>, u64) {
        self.ast.lock().map_or((None, u64::MAX), |mut entries| {
            (entries.get(key, Instant::now()), entries.generation)
        })
    }

    pub(crate) fn remember_outline(&self, key: CacheKey, outline: Arc<Outline>, generation: u64) {
        let bytes = outline.retained_bytes();
        if let Ok(mut entries) = self.ast.lock() {
            entries.insert(key, outline, bytes, generation, Instant::now());
        }
    }

    pub(crate) fn graph(&self, key: &CacheKey) -> (Option<Map<String, Value>>, u64) {
        let (bytes, generation) = self.graph.lock().map_or((None, u64::MAX), |mut entries| {
            (entries.get(key, Instant::now()), entries.generation)
        });
        (
            bytes.and_then(|bytes| serde_json::from_slice(&bytes).ok()),
            generation,
        )
    }

    pub(crate) fn remember_graph(
        &self,
        key: CacheKey,
        graph: &Map<String, Value>,
        generation: u64,
    ) {
        if let Ok(data) = serde_json::to_vec(graph)
            && let Ok(mut entries) = self.graph.lock()
        {
            let bytes = data.len();
            entries.insert(key, data.into(), bytes, generation, Instant::now());
        }
    }

    pub(crate) fn stats(&self) -> AnalysisCacheStats {
        AnalysisCacheStats {
            ast: self
                .ast
                .lock()
                .map_or(CacheStats::default(), |mut m| m.stats()),
            graph: self
                .graph
                .lock()
                .map_or(CacheStats::default(), |mut m| m.stats()),
        }
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut entries) = self.ast.lock() {
            entries.clear();
        }
        if let Ok(mut entries) = self.graph.lock() {
            entries.clear();
        }
    }
}

// A cache instance belongs to one admitted Workspace and its immutable filter.
// This digest is internal to the process, and is never accepted from an IPC client.
pub(crate) fn digest(kind: &[u8]) -> Sha256 {
    let mut hash = Sha256::new();
    field(&mut hash, POLICY);
    field(&mut hash, kind);
    hash
}

pub(crate) fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

pub(crate) fn file_key(kind: &[u8], path: &str, file: &Text) -> CacheKey {
    let mut hash = digest(kind);
    field(&mut hash, path.as_bytes());
    hash.update(file.device.to_le_bytes());
    hash.update(file.inode.to_le_bytes());
    field(&mut hash, file.text.as_bytes());
    hash.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_ttl_lru_and_clear_fence() {
        let now = Instant::now();
        let mut cache = Memo::<[u8]>::new(2, 1024, Duration::from_secs(2));
        let generation = cache.generation;
        let put = |cache: &mut Memo<[u8]>, key, at| {
            cache.insert([key; 32], Arc::from([key; 32]), 32, generation, at);
        };
        put(&mut cache, 1, now);
        put(&mut cache, 2, now);
        assert_eq!(cache.get(&[1; 32], now).unwrap()[0], 1);
        put(&mut cache, 3, now);
        assert!(cache.get(&[2; 32], now).is_none());
        assert_eq!(cache.stats.accounted_bytes, 2 * (ENTRY_OVERHEAD + 32));
        assert!(cache.get(&[1; 32], now + Duration::from_secs(2)).is_none());
        cache.insert([4; 32], Arc::from([0; 256]), 256, generation, now);
        assert!(cache.get(&[4; 32], now).is_none());
        cache.clear();
        put(&mut cache, 1, now);
        assert!(cache.get(&[1; 32], now).is_none());
        assert_eq!(cache.stats.accounted_bytes, 0);
    }
}
