//! Child-directory counts of immutable base directories.
//!
//! The canonical format stores no such count: a directory row is a name and a
//! serial, and an inode's reference count is not a POSIX link count. The
//! number of a base directory's bindings that are directories is therefore
//! derived, by visiting them in name order and reading the kinds of their
//! serials in bounded windows. A serial's kind is stable within its inode
//! scope. Different scopes can give the same directory bindings other kinds.
use crate::BaseView;
use layerfs_content::filesystem::tree::directory::{root_shapes, visit_serials};
use layerfs_content::filesystem::tree::inode::{visit_many, InodeReadWork};
use layerfs_content::filesystem::{DirectoryRoot, FilesystemRead, FilesystemRootId, InodeScope};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::object::Recency;
use layerfs_content::AuthenticatedObjects;
use layerfs_content::{ContentError, ContentResult, ObjectId};
use std::hash::{BuildHasher, RandomState};

/// Remembered counts. A fixed number of entries for the whole daemon, shared
/// by every Workspace through the canonical cache owner: it does not grow
/// with directories, files or mutations. At capacity each 80-byte count has
/// two bytes of bucket heads and ten of recency (slot and two links), or
/// 1,507,328 logical bytes in all, excluding padding and allocation overhead.
pub const DIRECTORY_COUNT_CAPACITY: usize = 16_384;
const END: u16 = u16::MAX;
const _: () = assert!(DIRECTORY_COUNT_CAPACITY <= END as usize);
/// Changed directories one Commit remembers counts for, one inode demand.
pub(crate) const REMEMBERED_DIRECTORIES: usize = 256;
/// Bindings whose kinds a derivation resolves together.
const WINDOW_ENTRIES: usize = 4096;
/// Inode pages one demand of them reads, at most 2 MiB of canonical bytes:
/// serials made together share pages, serials of all times may not.
const WINDOW_PAGES: usize = 256;

const NOT_REMEMBERED: ContentError = ContentError::ProviderFailure {
    what: "base directory count not resident",
};

pub(crate) type CountKey = (InodeScope, ObjectId);

/// A slot never moves. Only its place in the order of use can change.
struct Count {
    key: CountKey,
    count: u64,
    place: u32,
    bucket: u16,
    next: u16,
}

/// The index and the order of use name slots, keeping the full key only once.
/// Eviction reuses the oldest slot and loses only a derivable answer.
#[derive(Default)]
pub(crate) struct DirectoryCounts {
    hash: RandomState,
    heads: Vec<u16>,
    slots: Vec<Count>,
    order: Recency<u16>,
}
impl DirectoryCounts {
    fn bucket(&self, key: &CountKey) -> u16 {
        let hash = self.hash.hash_one((key.0.object(), key.1));
        (hash as usize % DIRECTORY_COUNT_CAPACITY) as u16
    }

    /// A bucket selects candidates only. Both identities must match on
    /// every hit, including updates of a count supplied by a Commit.
    fn find(&mut self, bucket: u16, key: &CountKey) -> Option<u16> {
        let mut slot = *self.heads.get(bucket as usize)?;
        while slot != END {
            let entry = &self.slots[slot as usize];
            if entry.key == *key {
                self.order.touch(entry.place);
                return Some(slot);
            }
            slot = entry.next;
        }
        None
    }

    pub(crate) fn get(&mut self, key: CountKey) -> Option<u64> {
        let slot = self.find(self.bucket(&key), &key)?;
        Some(self.slots[slot as usize].count)
    }

    pub(crate) fn insert(&mut self, key: CountKey, count: u64) {
        let bucket = self.bucket(&key);
        if let Some(slot) = self.find(bucket, &key) {
            self.slots[slot as usize].count = count;
            return;
        }
        if self.heads.is_empty() {
            self.heads.resize(DIRECTORY_COUNT_CAPACITY, END);
        }
        let full = self.slots.len() == DIRECTORY_COUNT_CAPACITY;
        let slot = if full {
            self.evict()
        } else {
            self.slots.len() as u16
        };
        // Read the head after eviction: the victim may be in this bucket.
        let entry = Count {
            key,
            count,
            place: self.order.add(slot),
            bucket,
            next: self.heads[bucket as usize],
        };
        if full {
            self.slots[slot as usize] = entry;
        } else {
            self.slots.push(entry);
        }
        self.heads[bucket as usize] = slot;
    }

    fn evict(&mut self) -> u16 {
        let moved = |slot: u16, to| self.slots[slot as usize].place = to;
        let slot = self.order.pop_oldest(moved).expect("full count cache");
        let Count { bucket, next, .. } = self.slots[slot as usize];
        let mut link = &mut self.heads[bucket as usize];
        while *link != slot {
            let current = *link;
            link = &mut self.slots[current as usize].next;
        }
        *link = next;
        slot
    }

    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }
}
impl BaseView {
    /// Equal name-to-serial mappings need the same allocation scope for
    /// their child kinds to agree across roots.
    pub(crate) fn count_key(&self, root: ObjectId) -> CountKey {
        (self.root().scope(), root)
    }

    /// The number of this base directory's bindings that are directories.
    /// Reads the directory root page for its entry count; see
    /// [`BaseView::subdirs_among`].
    pub fn subdirs(&self, value: InodeValue) -> ContentResult<u64> {
        self.subdirs_among(value, self.entries(value)?)
    }
    /// The child-directory count of a base directory with `entries` bindings.
    ///
    /// An empty directory answers without a read, a remembered root without a
    /// walk. Otherwise the directory's leaf pages are read in groups and its
    /// serials resolved [`WINDOW_ENTRIES`] at a time, no demand naming more
    /// than [`WINDOW_PAGES`] pages, so nothing held grows with the directory. That
    /// derivation is provider work: a memory-only client never performs it
    /// and reports the count as not resident instead, which leaves an owner
    /// visit undecided exactly like any other base fact it does not hold.
    pub(crate) fn subdirs_among(&self, value: InodeValue, entries: u64) -> ContentResult<u64> {
        if value.kind != InodeKind::Directory {
            return Err(ContentError::WrongLogicalRole);
        }
        if entries == 0 {
            return Ok(0);
        }
        let client = self.client();
        if let Some(count) = client.directory_count(self.count_key(value.content_root))? {
            return Ok(count);
        }
        if client.is_resident() {
            return Err(NOT_REMEMBERED);
        }
        let (mut listed, mut count) = (0_u64, 0_u64);
        let mut serials = Vec::with_capacity(WINDOW_ENTRIES.min(entries as usize));
        let mut kinds = |serials: &mut Vec<u64>| -> ContentResult<()> {
            let (mut found, work) = (0, &mut InodeReadWork::default());
            let each = |_, value: &InodeValue| {
                found += 1;
                count += u64::from(value.kind == InodeKind::Directory);
            };
            let table = self.table();
            visit_many(client.as_ref(), table, serials, WINDOW_PAGES, work, each)?;
            if found != serials.len() {
                return Err(ContentError::InvalidRecord("bound inode is absent"));
            }
            listed += found as u64;
            serials.clear();
            Ok(())
        };
        visit_serials(
            client.as_ref(),
            DirectoryRoot(value.content_root),
            |serial| {
                if serials.len() == WINDOW_ENTRIES {
                    kinds(&mut serials)?;
                }
                serials.push(serial);
                Ok(())
            },
        )?;
        kinds(&mut serials)?;
        if listed != entries {
            return Err(ContentError::InvalidRecord("directory entry count"));
        }
        client.remember_directory_count(self.count_key(value.content_root), count)?;
        Ok(count)
    }

    /// Remembers each changed directory's count under its content root in
    /// the just-built `root` (#367). A Commit gives every changed directory
    /// a new root, and without this the next change there lists the whole
    /// directory again in `subdirs_among`. `rows` are the Workspace's
    /// (serial, entries, subdirs): exact counts of what was constructed. A
    /// row whose new root page holds another entry count is not remembered.
    pub(crate) fn remember_constructed_counts(
        &self,
        objects: &dyn AuthenticatedObjects,
        root: FilesystemRootId,
        rows: &[(u64, u64, u64)],
    ) -> ContentResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let serials: Vec<u64> = rows.iter().map(|(serial, ..)| *serial).collect();
        let values = FilesystemRead::new(objects, root)?.lookup_inodes(&serials)?;
        let mut kept = Vec::with_capacity(rows.len());
        for (&(_, entries, subdirs), value) in rows.iter().zip(values) {
            let Some(value) = value.filter(|v| v.kind == InodeKind::Directory) else {
                continue;
            };
            if subdirs <= entries {
                kept.push((DirectoryRoot(value.content_root), entries, subdirs));
            }
        }
        // Every kept root page in one grouped demand (#810 F3): at most
        // REMEMBERED_DIRECTORIES pages, not one read per directory.
        let roots: Vec<DirectoryRoot> = kept.iter().map(|(root, ..)| *root).collect();
        let shapes = root_shapes(objects, &roots)?;
        let client = self.client();
        for ((root, entries, subdirs), (_, count)) in kept.into_iter().zip(shapes) {
            if count == entries {
                client.remember_constructed_count(self.count_key(root.0), subdirs)?;
            }
        }
        Ok(())
    }
}
