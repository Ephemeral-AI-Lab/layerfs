//! Which serials, directories and names this Workspace may hold rows of.
//!
//! A path the Workspace did not change is answered by the immutable base
//! alone. Each serial is marked before an inode row of it is inserted, and
//! each name and its directory before a name row is, so a read of an unmarked
//! one runs no statement: the answer is that there is no row. Names share the
//! bits of a filter of fixed size, so an unchanged name may count as marked;
//! the more names changed, the more do. A mark is never taken back when its
//! row leaves or its job fails, so a marked serial or name may have no row;
//! it is then read as any other. All marks leave together, when both tables
//! are empty.
use crate::{Overlay, OverlayResult, StatementKind};
use std::{
    collections::{hash_map::RandomState, BTreeMap},
    hash::{BuildHasher, Hasher},
};

/// Serials one bitmap covers. New files take consecutive serials.
const BITS: i64 = 1024;
/// Bitmaps of 128 bytes the three sets hold together: about 1 MB with their
/// keys and the free places of the tree. A mark beyond them marks everything.
const BITMAPS: usize = 4096;
/// Bits of the name filter: 32 KiB, allocated with the first changed name.
/// With 10,000 changed names one unchanged name in 180 counts as marked, with
/// 50,000 one in ten.
const NAME_BITS: usize = 1 << 18;

type Bitmaps = BTreeMap<i64, [u64; BITS as usize / 64]>;

#[derive(Default)]
pub(crate) struct Touched {
    inodes: Bitmaps,
    parents: Bitmaps,
    /// Serials that may have a predecessor row (`record_predecessor`).
    predecessors: Bitmaps,
    /// Two bits for each name marked, at the places its hash gives.
    names: Box<[u64]>,
    /// Per-instance seed initialized when `names` is first allocated.
    seed: u64,
    /// The bitmaps are used up: every serial and directory counts as marked.
    all: bool,
    /// The installed generation at the last time the tables were found empty.
    emptied: i64,
}
fn bit(serial: i64) -> (i64, usize, u64) {
    let place = serial.rem_euclid(BITS) as usize;
    (serial.div_euclid(BITS), place / 64, 1 << (place % 64))
}
fn marked(set: &Bitmaps, serial: i64) -> bool {
    let (key, word, mask) = bit(serial);
    set.get(&key).is_some_and(|bitmap| bitmap[word] & mask != 0)
}
/// The words and masks of one name's two bits in the filter.
fn name_bits(seed: u64, parent: i64, name: &[u8]) -> [(usize, u64); 2] {
    let mut hash = seed ^ (parent as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for &byte in name {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    // SplitMix64 finalizer so both halves depend uniformly on all input bytes,
    // preserving the Bloom filter's ~1/180 false-positive rate at 10,000 names.
    hash ^= hash >> 30;
    hash = hash.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash ^= hash >> 27;
    hash = hash.wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^= hash >> 31;
    [hash, hash >> 32].map(|place| {
        let place = place as usize & (NAME_BITS - 1);
        (place / 64, 1 << (place % 64))
    })
}
impl Touched {
    /// False only when no inode row of `serial` exists in any generation.
    pub fn inode(&self, serial: i64) -> bool {
        self.all || marked(&self.inodes, serial)
    }
    /// False only when no name row under `parent` exists in any generation.
    pub fn parent(&self, parent: i64) -> bool {
        self.all || marked(&self.parents, parent)
    }
    /// False only when no row of this name exists in any generation.
    pub fn name(&self, parent: i64, name: &[u8]) -> bool {
        !self.names.is_empty()
            && name_bits(self.seed, parent, name)
                .iter()
                .all(|(word, mask)| self.names[*word] & mask != 0)
    }
    /// False only when no predecessor of `serial` is recorded.
    pub fn predecessor(&self, serial: i64) -> bool {
        self.all || marked(&self.predecessors, serial)
    }
    pub fn mark_predecessor(&mut self, serial: i64) {
        self.mark(|touched| &mut touched.predecessors, serial);
    }
    pub fn mark_inode(&mut self, serial: i64) {
        self.mark(|touched| &mut touched.inodes, serial);
    }
    /// Marks one name and its directory.
    pub fn mark_name(&mut self, parent: i64, name: &[u8]) {
        self.mark(|touched| &mut touched.parents, parent);
        if self.names.is_empty() {
            self.names = vec![0; NAME_BITS / 64].into();
            self.seed = RandomState::new().build_hasher().finish();
        }
        for (word, mask) in name_bits(self.seed, parent, name) {
            self.names[word] |= mask;
        }
    }
    fn mark(&mut self, set: impl Fn(&mut Self) -> &mut Bitmaps, serial: i64) {
        if self.all {
            return;
        }
        let used = self.inodes.len() + self.parents.len() + self.predecessors.len();
        let (key, word, mask) = bit(serial);
        if used == BITMAPS && !set(self).contains_key(&key) {
            self.inodes.clear();
            self.parents.clear();
            self.predecessors.clear();
            self.all = true;
            return;
        }
        set(self).entry(key).or_default()[word] |= mask;
    }
    /// True when nothing is marked: both tables are empty.
    pub fn none(&self) -> bool {
        !self.all && self.inodes.is_empty() && self.parents.is_empty()
    }
}
impl Overlay {
    /// Forgets every mark once both tables are empty, as they are when a
    /// Commit's rows have been reclaimed, with the kept names of their inodes.
    /// The first time after a Commit, the pages SQLite keeps in memory and the
    /// places of the kept rows are given back as well: no row is left on them,
    /// and an idle Workspace would hold them until it is closed.
    pub(crate) fn forget_touched(&self) -> OverlayResult<()> {
        if self.touched.borrow().none() {
            return Ok(());
        }
        let rows = self.query(
            StatementKind::Reclaim,
            "SELECT EXISTS(SELECT 1 FROM fs_inode) OR EXISTS(SELECT 1 FROM fs_entry)",
            &[],
            0,
            |row| row.get::<_, bool>(0),
        )?;
        if rows == [false] {
            self.execute(StatementKind::Reclaim, crate::sql::PLACES_FORGET, &[], 0)?;
            let emptied = self.state()?.installed;
            let before = self.touched.replace(Touched {
                emptied,
                ..Touched::default()
            });
            if before.emptied != emptied {
                self.recent.take();
                self.connection.release_memory()?;
            }
        }
        Ok(())
    }
}
