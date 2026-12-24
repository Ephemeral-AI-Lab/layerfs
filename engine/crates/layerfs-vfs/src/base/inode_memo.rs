//! Inode values already read, by inode table and serial (layerfs-project#287).
//!
//! An inode table root is immutable, so the value a serial has in it never
//! changes. A tree walk asks each file's inode several times in a row: its
//! LOOKUP, its OPEN and its READ each walk the table from its root through the
//! decoded pages. Once a walk has checked a value, the same answer is given
//! from memory, and with it what a stat derived from the value's roots, which
//! are immutable too. The memo is a fixed table of slots apart from the object
//! allowance, like the decoded pages (#364): a slot holds one answer and a
//! later answer for the same slot replaces it, so it never grows and never
//! evicts anything else. A miss walks the table as before, and only a
//! checked, present value is remembered.
use crate::CanonicalClient;
use layerfs_content::object::inode_leaf::InodeValue;
use layerfs_content::ObjectId;
use std::sync::Mutex;

/// Most slots one cache keeps.
const MAXIMUM_SLOTS: usize = 4096;
/// The memo takes at most this fraction of its cache's allowance.
const ALLOWANCE_SHARE: usize = 64;

/// What a stat derives from an inode value's content root: the length of a
/// regular file or of a symlink's target, or a directory's entries and how
/// many of them are directories.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Extent {
    Length(u64),
    Entries { all: u64, directories: u64 },
}
/// One inode value and, once a stat derived it, its extent.
pub(crate) type Remembered = (InodeValue, Option<Extent>);

type Slot = Option<(ObjectId, u64, Remembered)>;

/// The inode values of one cache, by inode table root and serial.
pub(crate) struct InodeMemo {
    slots: usize,
    /// Empty until the first value is remembered.
    table: Mutex<Vec<Slot>>,
}
impl InodeMemo {
    /// The memo of a cache with `allowance` bytes: none below one slot.
    pub(crate) fn new(allowance: usize) -> Self {
        let slots = allowance / ALLOWANCE_SHARE / std::mem::size_of::<Slot>();
        Self {
            slots: slots.min(MAXIMUM_SLOTS),
            table: Mutex::new(Vec::new()),
        }
    }
    fn slot(&self, table: ObjectId, serial: u64) -> usize {
        let mut head = [0; 8];
        head.copy_from_slice(&table.to_bytes()[..8]);
        let mixed = u64::from_le_bytes(head) ^ serial.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (mixed % self.slots as u64) as usize
    }
    fn get(&self, table: ObjectId, serial: u64) -> Option<Remembered> {
        if self.slots == 0 {
            return None;
        }
        let at = self.slot(table, serial);
        let memo = self.table.lock().ok()?;
        match memo.get(at) {
            Some(Some((kept, kept_serial, value))) if *kept == table && *kept_serial == serial => {
                Some(*value)
            }
            _ => None,
        }
    }
    fn put(&self, table: ObjectId, serial: u64, value: InodeValue) {
        if self.slots == 0 {
            return;
        }
        let at = self.slot(table, serial);
        // A poisoned memo remembers nothing more: every read walks the table.
        let Ok(mut memo) = self.table.lock() else {
            return;
        };
        if memo.is_empty() {
            memo.resize(self.slots, None);
        }
        let held = |kept: &(ObjectId, u64, Remembered)| kept.0 == table && kept.1 == serial;
        if !memo[at].as_ref().is_some_and(held) {
            memo[at] = Some((table, serial, (value, None)));
        }
    }
    /// Adds an extent to the slot that still holds its value.
    fn extend(&self, table: ObjectId, serial: u64, extent: Extent) {
        if self.slots == 0 {
            return;
        }
        let at = self.slot(table, serial);
        let Ok(mut memo) = self.table.lock() else {
            return;
        };
        if let Some(Some((kept, kept_serial, (_, known)))) = memo.get_mut(at) {
            if *kept == table && *kept_serial == serial {
                *known = Some(extent);
            }
        }
    }
}
impl CanonicalClient {
    /// The value of `serial` in the inode table `table`, when a walk this
    /// cache's clients made checked it and its slot still holds it.
    pub(crate) fn remembered_inode(&self, table: ObjectId, serial: u64) -> Option<Remembered> {
        self.cache.inodes.get(table, serial)
    }
    /// Remembers one value a walk of the inode table `table` checked.
    pub(crate) fn remember_inode(&self, table: ObjectId, serial: u64, value: InodeValue) {
        self.cache.inodes.put(table, serial, value);
    }
    /// Remembers what a stat derived from the value of `serial` in `table`.
    pub(crate) fn remember_extent(&self, table: ObjectId, serial: u64, extent: Extent) {
        self.cache.inodes.extend(table, serial, extent);
    }
}
