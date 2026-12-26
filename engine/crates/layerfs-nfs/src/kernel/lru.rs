//! O(1) LRU map for implicit kernel descriptors.
use std::collections::HashMap;

struct Slot<V> {
    value: V,
    prev: Option<u64>,
    next: Option<u64>,
    linked: bool,
}

/// Key-addressed cache with O(1) LRU eviction over evictable entries.
///
/// Entries marked non-evictable (pinned files, claimed directories) stay in the
/// map by key outside the eviction chain, so eviction pops the oldest
/// evictable entry in O(1) without scanning or allocating.
pub(crate) struct LruMap<V> {
    entries: HashMap<u64, Slot<V>>,
    oldest: Option<u64>,
    newest: Option<u64>,
}

impl<V> Default for LruMap<V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            oldest: None,
            newest: None,
        }
    }
}

impl<V> LruMap<V> {
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn contains_key(&self, key: &u64) -> bool {
        self.entries.contains_key(key)
    }

    pub(crate) fn get(&self, key: &u64) -> Option<&V> {
        self.entries.get(key).map(|slot| &slot.value)
    }

    pub(crate) fn get_mut(&mut self, key: &u64) -> Option<&mut V> {
        self.entries.get_mut(key).map(|slot| &mut slot.value)
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = u64> + '_ {
        self.entries.keys().copied()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&u64, &V)> + '_ {
        self.entries.iter().map(|(key, slot)| (key, &slot.value))
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &V> + '_ {
        self.entries.values().map(|slot| &slot.value)
    }

    pub(crate) fn insert(&mut self, key: u64, value: V, evictable: bool) -> Option<V> {
        self.unlink(key);
        let old = self
            .entries
            .insert(
                key,
                Slot {
                    value,
                    prev: None,
                    next: None,
                    linked: false,
                },
            )
            .map(|slot| slot.value);
        if evictable {
            self.link_newest(key);
        }
        old
    }

    pub(crate) fn remove(&mut self, key: &u64) -> Option<V> {
        self.unlink(*key);
        self.entries.remove(key).map(|slot| slot.value)
    }

    pub(crate) fn touch(&mut self, key: u64) {
        if self.newest == Some(key) {
            return;
        }
        if self.entries.get(&key).is_some_and(|slot| slot.linked) {
            self.unlink(key);
            self.link_newest(key);
        }
    }

    pub(crate) fn set_evictable(&mut self, key: u64, evictable: bool) {
        if evictable {
            self.link_newest(key);
        } else {
            self.unlink(key);
        }
    }

    pub(crate) fn pop_oldest(&mut self) -> Option<(u64, V)> {
        let key = self.oldest?;
        let value = self.remove(&key)?;
        Some((key, value))
    }

    fn unlink(&mut self, key: u64) {
        let Some(slot) = self.entries.get_mut(&key) else {
            return;
        };
        if !slot.linked {
            return;
        }
        let prev = slot.prev.take();
        let next = slot.next.take();
        slot.linked = false;
        match prev {
            Some(prev_key) => {
                if let Some(prev_slot) = self.entries.get_mut(&prev_key) {
                    prev_slot.next = next;
                }
            }
            None => self.oldest = next,
        }
        match next {
            Some(next_key) => {
                if let Some(next_slot) = self.entries.get_mut(&next_key) {
                    next_slot.prev = prev;
                }
            }
            None => self.newest = prev,
        }
    }

    fn link_newest(&mut self, key: u64) {
        let Some(slot) = self.entries.get_mut(&key) else {
            return;
        };
        if slot.linked {
            return;
        }
        let tail = self.newest;
        slot.prev = tail;
        slot.next = None;
        slot.linked = true;
        match tail {
            Some(tail_key) => {
                if let Some(tail_slot) = self.entries.get_mut(&tail_key) {
                    tail_slot.next = Some(key);
                }
            }
            None => self.oldest = Some(key),
        }
        self.newest = Some(key);
    }
}

pub(crate) struct IntoIter<V>(std::collections::hash_map::IntoIter<u64, Slot<V>>);

impl<V> Iterator for IntoIter<V> {
    type Item = (u64, V);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(key, slot)| (key, slot.value))
    }
}

impl<V> IntoIterator for LruMap<V> {
    type Item = (u64, V);
    type IntoIter = IntoIter<V>;

    fn into_iter(self) -> Self::IntoIter {
        IntoIter(self.entries.into_iter())
    }
}
