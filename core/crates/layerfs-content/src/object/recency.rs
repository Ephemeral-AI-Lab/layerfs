//! The order in which the entries of a cache were last used.
//!
//! A cache that releases its least recently used entry gives every hit a new
//! place at the young end of that order. [`Recency`] does so by changing the
//! links of four entries, however many there are: it searches nothing and
//! leaves no work to whoever needs room next.
//!
//! An entry stands at a place, a number its owner keeps beside the value and
//! names on a hit. Places have no gaps: when the oldest entry leaves, the one
//! at the last place moves into the place it left, and the owner is told. So
//! the memory is that of the entries held, in blocks that are allocated and
//! freed one at a time, and no call moves more than one entry.

/// Entries of one block.
const BLOCK: usize = 1_024;
/// The place of no entry: what lies beyond either end of the order.
const END: u32 = u32::MAX;

struct Entry<K> {
    key: K,
    older: u32,
    newer: u32,
}

/// Keys in their order of use; see the module documentation.
pub struct Recency<K> {
    /// Every block but the last is full.
    blocks: Vec<Vec<Entry<K>>>,
    oldest: u32,
    newest: u32,
}
impl<K> Default for Recency<K> {
    fn default() -> Self {
        Self {
            blocks: Vec::new(),
            oldest: END,
            newest: END,
        }
    }
}
impl<K: Copy> Recency<K> {
    /// Adds `key` as used now and answers its place.
    pub fn add(&mut self, key: K) -> u32 {
        // Every entry is charged more than a hundred bytes by its cache.
        let place = u32::try_from(self.len()).expect("fewer than 2^32 cached entries");
        let entry = Entry {
            key,
            older: END,
            newer: END,
        };
        match self.blocks.last_mut().filter(|last| last.len() < BLOCK) {
            Some(last) => last.push(entry),
            None => {
                let mut block = Vec::with_capacity(BLOCK);
                block.push(entry);
                self.blocks.push(block);
            }
        }
        self.join(self.newest, place);
        self.join(place, END);
        place
    }
    /// The entry at `place` is used now.
    pub fn touch(&mut self, place: u32) {
        if place == self.newest {
            return;
        }
        let Entry { older, newer, .. } = *self.entry(place);
        self.join(older, newer);
        self.join(self.newest, place);
        self.join(place, END);
    }
    /// Takes out the key that was used longest ago. When another entry moves
    /// into its place, `moved` is told that entry's key and its new place.
    pub fn pop_oldest(&mut self, moved: impl FnOnce(K, u32)) -> Option<K> {
        let place = self.oldest;
        if place == END {
            return None;
        }
        let newer = self.entry(place).newer;
        self.join(END, newer);
        let block = self.blocks.last_mut()?;
        let last = block.pop()?;
        if block.is_empty() {
            self.blocks.pop();
        }
        if place as usize == self.len() {
            return Some(last.key);
        }
        let Entry { key, older, newer } = last;
        let left = std::mem::replace(self.entry(place), last);
        self.join(older, place);
        self.join(place, newer);
        moved(key, place);
        Some(left.key)
    }

    fn len(&self) -> usize {
        let last = self.blocks.last().map_or(BLOCK, Vec::len);
        self.blocks.len() * BLOCK + last - BLOCK
    }
    fn entry(&mut self, place: u32) -> &mut Entry<K> {
        let place = place as usize;
        &mut self.blocks[place / BLOCK][place % BLOCK]
    }
    /// Lets `newer` follow `older`; either may be an end.
    fn join(&mut self, older: u32, newer: u32) {
        match older {
            END => self.oldest = newer,
            place => self.entry(place).newer = newer,
        }
        match newer {
            END => self.newest = older,
            place => self.entry(place).older = older,
        }
    }
}
