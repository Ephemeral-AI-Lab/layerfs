//! A bounded map that evicts its least recently used entries (#272).
//!
//! Recency is counted in epochs: [`ObjectLru::begin`] starts one, and
//! [`ObjectLru::touch`] and [`ObjectLru::admit`] stamp entries with it. When
//! admitting would exceed the limit, the oldest entries by `(stamp, key)` are
//! evicted, so eviction is deterministic, and an entry stamped in the current
//! epoch is never evicted: what the caller is using stays. If those protected
//! entries and the incoming ones together exceed the limit, the incoming ones
//! are admitted in order up to the limit. Values are stored and evicted by
//! move, never copied.

use std::collections::HashMap;
use std::hash::Hash;

/// Entries keyed by `K`, at most `limit` of them; see the module documentation.
pub struct ObjectLru<K, V> {
    entries: HashMap<K, (V, u64)>,
    epoch: u64,
    limit: usize,
}

impl<K: Copy + Eq + Hash + Ord, V> ObjectLru<K, V> {
    /// An empty map holding at most `limit` entries (at least one).
    pub fn new(limit: usize) -> Self {
        Self {
            entries: HashMap::new(),
            epoch: 0,
            limit: limit.max(1),
        }
    }

    /// Starts an epoch: entries stamped before it may be evicted again.
    pub fn begin(&mut self) {
        self.epoch += 1;
    }

    /// The entry for `key`, without changing its recency.
    pub fn peek(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|(value, _)| value)
    }

    /// The entry for `key`, stamped with the current epoch.
    pub fn touch(&mut self, key: &K) -> Option<&V> {
        let epoch = self.epoch;
        self.entries.get_mut(key).map(|(value, stamp)| {
            *stamp = epoch;
            &*value
        })
    }

    /// Holds `incoming`, stamped with the current epoch, evicting the oldest
    /// entries from earlier epochs to stay within the limit.
    pub fn admit(&mut self, incoming: Vec<(K, V)>) {
        let new = incoming
            .iter()
            .filter(|(key, _)| !self.entries.contains_key(key));
        let excess = (self.entries.len() + new.count()).saturating_sub(self.limit);
        if excess > 0 {
            let mut old: Vec<(u64, K)> = self
                .entries
                .iter()
                .filter(|(_, (_, stamp))| *stamp < self.epoch)
                .map(|(key, (_, stamp))| (*stamp, *key))
                .collect();
            old.sort_unstable();
            for (_, key) in old.into_iter().take(excess) {
                self.entries.remove(&key);
            }
        }
        for (key, value) in incoming {
            if self.entries.len() >= self.limit && !self.entries.contains_key(&key) {
                break;
            }
            self.entries.insert(key, (value, self.epoch));
        }
    }
}
