//! Exact kernel references and the parents retained by directory custody.
use super::directories::{CookieStore, CookieUndo, DirectoryState, OpenDisposals};
use super::files::FileReferences;
use super::journal::{JournalMap, OwnerTable};
use crate::custody::orphan::{Left, Orphan, MAX_DEFERRED_ORPHANS};
use crate::{BaseSource, CapturedReader, Inode, KernelMount, OpenFile, OperationOwner};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The folder of a lookup row whose file the kernel looked up in several
/// folders, or in one this mount does not know. No file has this serial.
pub(crate) const ANY_FOLDER: u64 = 0;
/// In place of a lookup row's folder: no answer with the file is on its way
/// to the kernel. No file has this serial.
pub(crate) const ARRIVED: u64 = u64::MAX;
/// In place of a lookup row's folder: 2..=`INLINE_FOLDERS` distinct parent
/// folders are stored in `OpenState::lookup_spill`. No file has this serial.
pub(crate) const SPILL_FOLDERS: u64 = u64::MAX - 1;
/// Distinct parent folders kept per lookup row before falling back to every
/// folder the kernel knows (`ANY_FOLDER`).
pub(crate) const INLINE_FOLDERS: usize = 4;
/// Multi-folder spill payload for lookup rows with `folder == SPILL_FOLDERS`.
/// Invariant: `row.folder == SPILL_FOLDERS <=> OpenState::lookup_spill.rows.contains_key(&serial)`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SpillFolders {
    pub ids: [u64; INLINE_FOLDERS],
    pub len: u8,
}
/// One file's lookup row of the mount: its owner, the kernel's count of it,
/// which only the mount's own root holds at zero, and the folder whose
/// LOOKUP gave it out (`ARRIVED`, `ANY_FOLDER`, `SPILL_FOLDERS`, or one serial).
#[derive(Clone, Copy)]
pub(crate) struct KernelReference {
    pub owner: std::num::NonZeroU64,
    pub count: u64,
    pub folder: u64,
}
const _: () = assert!(std::mem::size_of::<KernelReference>() == 24);
const _: () = assert!(std::mem::size_of::<Option<KernelReference>>() == 24);
const _: () = assert!(std::mem::size_of::<(u64, Option<KernelReference>)>() == 32);
impl KernelReference {
    /// Whether a request that names the file tells something new: the file
    /// was given out once, so the kernel has its inode from that answer. Of
    /// several answers one may still be on its way.
    pub fn arrives(&self) -> bool {
        self.count == 1 && self.folder != ARRIVED
    }
}
/// One kernel-known directory's retained position: the mount owner that
/// knows it, its parent and its name in that parent when it was recorded.
#[derive(Clone)]
pub(crate) struct KernelParent {
    /// Whether it is known to be there. After a merge took it away, only a LOOKUP
    /// tells where it went, if the folder that holds it now is new here too.
    pub known: bool,
    pub owner: u64,
    pub parent: u64,
    pub name: Box<[u8]>,
}
#[derive(Clone)]
struct DeferredOrphan {
    inode: Arc<Inode>,
    left: Left,
}

/// Ordinary orphan owners retain their original size. Only deferred owners
/// occupy the bounded payload index and its separate undo journal.
#[derive(Default)]
pub(crate) struct OrphanMap {
    pub owners: JournalMap<i64, Orphan>,
    deferred: JournalMap<i64, DeferredOrphan>,
    /// Payloads present at job entry plus new deferrals this job. A removed
    /// slot remains charged until its undo entry is settled.
    reserved: usize,
}
impl OrphanMap {
    pub fn defer(&mut self, key: i64, mut inode: Inode, left: Left) -> bool {
        if self.reserved == MAX_DEFERRED_ORPHANS {
            return false;
        }
        self.reserved += 1;
        inode.inherited_cutoff = inode.size;
        inode.entries = 0;
        self.deferred.put(
            key,
            DeferredOrphan {
                inode: Arc::new(inode),
                left,
            },
        );
        true
    }
    pub fn deferred_inode(&self, key: i64) -> Option<&Inode> {
        self.deferred.rows.get(&key).map(|row| row.inode.as_ref())
    }
    /// What the unlinking job left of a file: known while its orphan is
    /// deferred and no queue item stands for it.
    pub fn left(&self, key: i64) -> Left {
        let row = self.deferred.rows.get(&key);
        row.map_or(Left::Unknown, |row| row.left)
    }
    pub fn materialized(&mut self, key: i64) {
        self.deferred.remove(key);
    }
    pub fn remove(&mut self, key: i64) {
        self.owners.remove(key);
        self.deferred.remove(key);
    }
    pub fn commit(&mut self) {
        self.owners.commit();
        self.deferred.commit();
        self.reserved = self.deferred_count();
    }
    pub fn rollback(&mut self) {
        self.owners.rollback();
        self.deferred.rollback();
        self.reserved = self.deferred_count();
    }
    pub fn deferred_count(&self) -> usize {
        self.deferred.rows.len()
    }
}
#[derive(Default)]
pub(crate) struct OpenState {
    /// The attached or revoked mount's lookup rows by serial: only one mount
    /// has any. Each is one reference on its file, recorded nowhere else.
    pub kernel: JournalMap<u64, KernelReference>,
    /// Multi-folder spill rows for `kernel` entries with `folder == SPILL_FOLDERS`.
    pub lookup_spill: JournalMap<u64, SpillFolders>,
    pub parents: JournalMap<u64, KernelParent>,
    /// The mount's names of the files it references, by serial
    /// (`kernel/names.rs`); `naming` holds the owner of a writeback mount.
    pub names: crate::kernel::names::NameTable,
    pub naming: JournalMap<(), u64>,
    /// Set when such a mount's file open for writing gains a name (a rename
    /// or a link): capture refuses until the next watch (`kernel/writeback.rs`).
    pub replaced: JournalMap<(), ()>,
    /// Descriptors by owner; requests are (kernel mount owner or 0, request).
    pub files: OwnerTable<(u64, i64), OpenFile>,
    /// Writable descriptors of a writeback mount, counted by (mount, serial).
    pub kernel_writers: JournalMap<(u64, u64), u64>,
    /// The references that are no lookup row of the mount. No row is empty.
    pub custody: JournalMap<i64, FileReferences>,
    pub orphans: OrphanMap,
    /// Orphans no one holds whose release waits for others, with the payload
    /// cells each may hold (`reclaim/forgotten.rs`).
    pub forgotten: JournalMap<i64, usize>,
    /// Files followed as appends for their whole-content digest (#364), at
    /// most `FOLLOWED_FILES`.
    pub digests: JournalMap<i64, crate::generation::captured::digest::Digesting>,
    /// One attached/revoked mount, restored by whole-job rollback.
    pub mount: Option<(KernelMount, bool)>,
    /// Directory handles by owner; requests are (kernel mount owner, request).
    pub directories: OwnerTable<(u64, u64), DirectoryState>,
    pub operations: OwnerTable<i64, OperationOwner>,
    pub captured: OwnerTable<i64, CapturedReader>,
    pub sources: JournalMap<(u64, i64), BaseSource>,
    pub cookies: BTreeMap<u64, CookieStore>,
    pub cookie_undo: Vec<CookieUndo>,
    pub disposals: OpenDisposals,
}
impl OpenState {
    pub fn commit(&mut self) {
        self.kernel.commit();
        self.lookup_spill.commit();
        self.parents.commit();
        self.names.commit(&mut self.disposals);
        self.naming.commit();
        self.replaced.commit();
        self.files.commit();
        self.kernel_writers.commit();
        self.custody.commit();
        self.orphans.commit();
        self.forgotten.commit();
        self.digests.commit();
        self.directories.commit();
        self.operations.commit();
        self.captured.commit();
        self.sources.commit();
        self.commit_cookies();
    }
    pub fn rollback(&mut self) {
        self.kernel.rollback();
        self.lookup_spill.rollback();
        self.parents.rollback();
        self.names.rollback();
        self.naming.rollback();
        self.replaced.rollback();
        self.files.rollback();
        self.kernel_writers.rollback();
        self.custody.rollback();
        self.orphans.rollback();
        self.forgotten.rollback();
        self.digests.rollback();
        self.directories.rollback();
        self.operations.rollback();
        self.captured.rollback();
        self.sources.rollback();
        self.rollback_cookies();
    }
}
