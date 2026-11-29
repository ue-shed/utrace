//! Byte-budgeted caches for decoded index data.

use std::collections::BTreeMap;
use std::hash::Hash;
use std::sync::Arc;

use rustc_hash::FxHashMap;

pub(super) struct DecodeCache<K, V> {
    budget: usize,
    used: usize,
    clock: u64,
    entries: FxHashMap<K, (u64, usize, Arc<V>)>,
    oldest: BTreeMap<u64, K>,
}

impl<K: Copy + Eq + Hash, V> DecodeCache<K, V> {
    pub(super) fn new(budget: usize) -> Self {
        Self {
            budget,
            used: 0,
            clock: 0,
            entries: FxHashMap::default(),
            oldest: BTreeMap::new(),
        }
    }

    pub(super) fn get(&mut self, key: K) -> Option<Arc<V>> {
        let (stamp, _, value) = self.entries.get_mut(&key)?;
        self.oldest.remove(stamp);
        self.clock += 1;
        *stamp = self.clock;
        self.oldest.insert(*stamp, key);
        Some(Arc::clone(value))
    }

    pub(super) fn insert(&mut self, key: K, value: Arc<V>, heap_bytes: usize) {
        // Include inline storage and estimate reference, map and tree overhead.
        let weight = heap_bytes.saturating_add(size_of::<V>() + 2 * size_of::<K>() + 96);
        if weight > self.budget {
            return;
        }
        if let Some((stamp, old_weight, _)) = self.entries.remove(&key) {
            self.used -= old_weight;
            self.oldest.remove(&stamp);
        }
        while self.used > self.budget - weight {
            let (_, key) = self.oldest.pop_first().expect("cache contains entries");
            let (_, weight, _) = self.entries.remove(&key).expect("cache entry exists");
            self.used -= weight;
        }
        self.clock += 1;
        self.oldest.insert(self.clock, key);
        self.entries.insert(key, (self.clock, weight, value));
        self.used += weight;
    }
}
