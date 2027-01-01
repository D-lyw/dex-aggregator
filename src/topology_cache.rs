//! Per-instance cache for static route topology discovery.
//!
//! `discover_paths` only depends on the immutable `PoolIndex` (plus the
//! instance-level bridge-token list and ERC4626 index that are derived from
//! it). It never reads AMM state, prices, or amounts. Therefore results can
//! be cached for the lifetime of a `DexAggregator` instance without changing
//! route output.
//!
//! The cache is intentionally instance-scoped (not process-global) so that
//! different chains / pool-index instances can never share topology, and it
//! is bounded to prevent unbounded memory growth.

use crate::path_finder::SwapPath;
use alloy::primitives::Address;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// `(normalized_token_in, normalized_token_out, include_3hop)`
pub type TopologyCacheKey = (Address, Address, bool);

/// Upper bound for cached topology entries.
///
/// Sized to cover a full set of active trading pairs (2-hop + 3-hop variants)
/// without thrashing under normal multi-pair workloads.
pub const DEFAULT_TOPOLOGY_CACHE_CAPACITY: usize = 256;

struct CacheEntry {
    last_used: u64,
    paths: Arc<[SwapPath]>,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<TopologyCacheKey, CacheEntry>,
    tick: u64,
}

/// Small bounded LRU cache of discovered path lists.
pub struct TopologyCache {
    capacity: usize,
    state: Mutex<CacheState>,
}

impl Default for TopologyCache {
    fn default() -> Self {
        Self::new(DEFAULT_TOPOLOGY_CACHE_CAPACITY)
    }
}

impl TopologyCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            state: Mutex::new(CacheState::default()),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn get(&self, key: &TopologyCacheKey) -> Option<Arc<[SwapPath]>> {
        let mut state = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.tick = state.tick.wrapping_add(1);
        let tick = state.tick;
        state.entries.get_mut(key).map(|entry| {
            entry.last_used = tick;
            entry.paths.clone()
        })
    }

    pub fn insert(&self, key: TopologyCacheKey, paths: Arc<[SwapPath]>) {
        let mut state = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.tick = state.tick.wrapping_add(1);
        let tick = state.tick;

        if !state.entries.contains_key(&key) && state.entries.len() >= self.capacity {
            if let Some(evict_key) = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| *k)
            {
                state.entries.remove(&evict_key);
            }
        }

        state.entries.insert(
            key,
            CacheEntry {
                last_used: tick,
                paths,
            },
        );
    }

    pub fn len(&self) -> usize {
        match self.state.lock() {
            Ok(g) => g.entries.len(),
            Err(poisoned) => poisoned.into_inner().entries.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(n: u8) -> Address {
        Address::from([n; 20])
    }

    fn empty_paths(marker: usize) -> Arc<[SwapPath]> {
        // Content is irrelevant for LRU tests; use a distinguishable count.
        let paths: Vec<SwapPath> = (0..marker).map(|_| SwapPath::default()).collect();
        Arc::from(paths)
    }

    #[test]
    fn lru_evicts_least_recently_used_entry() {
        let cache = TopologyCache::new(2);
        let k1 = (addr(1), addr(2), false);
        let k2 = (addr(1), addr(3), false);
        let k3 = (addr(1), addr(4), false);

        cache.insert(k1, empty_paths(1));
        cache.insert(k2, empty_paths(2));
        assert_eq!(cache.len(), 2);

        // Touch k1 so k2 becomes the least recently used.
        let hit = cache.get(&k1).expect("k1 should be cached");
        assert_eq!(hit.len(), 1);

        cache.insert(k3, empty_paths(3));
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&k2).is_none(), "k2 should have been evicted");
        assert!(cache.get(&k1).is_some());
        assert!(cache.get(&k3).is_some());
    }

    #[test]
    fn key_includes_include_3hop_flag() {
        let cache = TopologyCache::new(4);
        let k_false = (addr(1), addr(2), false);
        let k_true = (addr(1), addr(2), true);

        cache.insert(k_false, empty_paths(1));
        cache.insert(k_true, empty_paths(2));

        assert_eq!(cache.get(&k_false).expect("2hop cached").len(), 1);
        assert_eq!(cache.get(&k_true).expect("3hop cached").len(), 2);
    }

    #[test]
    fn empty_results_are_cacheable() {
        let cache = TopologyCache::new(4);
        let key = (addr(9), addr(10), true);
        cache.insert(key, empty_paths(0));
        let hit = cache.get(&key).expect("empty topology should be cached");
        assert!(hit.is_empty());
    }
}
