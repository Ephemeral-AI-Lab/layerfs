//! Exact kernel references and the parents retained by directory custody.
use super::directories::{CookieStore, CookieUndo, DirectoryState, OpenDisposals};
use super::files::FileReferences;
use super::journal::{JournalMap, OwnerTable};
use crate::custody::orphan::Orphan;
use crate::{
    BaseSource, CapturedReader, FileRead, KernelMount, LookupOwner, OpenFile, OperationOwner,
};
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub(crate) struct KernelReference {
    pub owner: u64,
    pub count: u64,
    pub implicit: bool,
}
/// One kernel-known directory's retained position: the mount owner that
/// knows it, its parent and its name in that parent when it was recorded.
#[derive(Clone)]
pub(crate) struct KernelParent {
    pub owner: u64,
    pub parent: u64,
    pub name: Box<[u8]>,
}
/// Journaled orphan map that tracks the exact count of currently deferred
/// (in-memory, unmaterialized) orphans alongside every `put`, `remove`, and
/// `rollback`, so a rolled-back job always restores the count.
#[derive(Default)]
pub(crate) struct OrphanMap {
    pub rows: BTreeMap<i64, Orphan>,
    undo: Vec<(i64, Option<Orphan>)>,
    deferred: usize,
    peak_deferred: usize,
}
impl OrphanMap {
    pub fn put(&mut self, key: i64, value: Orphan) {
        let now_deferred = value.deferred.is_some();
        let before = self.rows.insert(key, value);
        let was_deferred = before.as_ref().is_some_and(|o| o.deferred.is_some());
        match (was_deferred, now_deferred) {
            (false, true) => self.deferred += 1,
            (true, false) => self.deferred -= 1,
            _ => {}
        }
        self.undo.push((key, before));
    }
    pub fn remove(&mut self, key: i64) {
        if let Some(before) = self.rows.remove(&key) {
            if before.deferred.is_some() {
                self.deferred -= 1;
            }
            self.undo.push((key, Some(before)));
        }
    }
    pub fn commit(&mut self) {
        self.undo.clear();
        if self.deferred > self.peak_deferred {
            self.peak_deferred = self.deferred;
        }
    }
    pub fn rollback(&mut self) {
        for (key, before) in self.undo.drain(..).rev() {
            let current = self.rows.remove(&key);
            if current.as_ref().is_some_and(|o| o.deferred.is_some()) {
                self.deferred -= 1;
            }
            if let Some(value) = before {
                if value.deferred.is_some() {
                    self.deferred += 1;
                }
                self.rows.insert(key, value);
            }
        }
    }
    pub fn deferred_count(&self) -> usize {
        self.deferred
    }
    pub fn peak_deferred(&self) -> usize {
        self.peak_deferred
    }
}
#[derive(Default)]
pub(crate) struct OpenState {
    pub kernel: JournalMap<(u64, u64), KernelReference>,
    pub parents: JournalMap<u64, KernelParent>,
    /// A writeback mount's names of the regular files it references, by
    /// serial (`kernel/names.rs`); `naming` holds the owner of the mount
    /// that records them.
    pub names: crate::kernel::names::NameTable,
    pub naming: JournalMap<(), u64>,
    /// Set when such a mount's file open for writing gains a name (a rename
    /// or a link): capture refuses until the next watch (`kernel/writeback.rs`).
    pub replaced: JournalMap<(), ()>,
    /// Descriptors by owner; requests are (kernel mount owner or 0, request).
    pub files: OwnerTable<(u64, i64), OpenFile>,
    /// Writable descriptors of a writeback mount, counted by (mount, serial).
    pub kernel_writers: JournalMap<(u64, u64), u64>,
    pub reads: OwnerTable<i64, FileRead>,
    pub lookups: OwnerTable<i64, LookupOwner>,
    pub custody: JournalMap<i64, FileReferences>,
    pub orphans: OrphanMap,
    /// Serials whose active row `keep_live_row` carried and nothing wrote
    /// since: their only change is a live mtime, which is not counted dirty.
    pub kept_live: JournalMap<i64, ()>,
    /// Files followed as appends for their whole-content digest (#364).
    pub digests: JournalMap<i64, crate::generation::captured::digest::Digesting>,
    /// The last file finished with no descriptor: serial, content sequence
    /// and followed state, so its next chunked append resumes. One slot.
    pub resumable: JournalMap<(), (i64, i64, crate::generation::captured::digest::Digesting)>,
    pub waits: JournalMap<(i64, i64), ()>,
    /// One attached/revoked mount, restored by whole-job rollback.
    pub mount: Option<(KernelMount, bool)>,
    /// Directory handles by owner; requests are (kernel mount owner, request).
    pub directories: OwnerTable<(u64, u64), DirectoryState>,
    pub operations: OwnerTable<i64, OperationOwner>,
    pub captured: OwnerTable<i64, CapturedReader>,
    pub captured_generations: JournalMap<i64, u64>,
    pub sources: JournalMap<(u64, i64), BaseSource>,
    pub cookies: BTreeMap<u64, CookieStore>,
    pub cookie_undo: Vec<CookieUndo>,
    pub disposals: OpenDisposals,
}
impl OpenState {
    pub fn commit(&mut self) {
        self.kernel.commit();
        self.parents.commit();
        self.names.commit(&mut self.disposals);
        self.naming.commit();
        self.replaced.commit();
        self.files.commit();
        self.kernel_writers.commit();
        self.reads.commit();
        self.lookups.commit();
        self.custody.commit();
        self.orphans.commit();
        self.kept_live.commit();
        self.digests.commit();
        self.resumable.commit();
        self.waits.commit();
        self.directories.commit();
        self.operations.commit();
        self.captured.commit();
        self.captured_generations.commit();
        self.sources.commit();
        self.commit_cookies();
    }
    pub fn rollback(&mut self) {
        self.kernel.rollback();
        self.parents.rollback();
        self.names.rollback();
        self.naming.rollback();
        self.replaced.rollback();
        self.files.rollback();
        self.kernel_writers.rollback();
        self.reads.rollback();
        self.lookups.rollback();
        self.custody.rollback();
        self.orphans.rollback();
        self.kept_live.rollback();
        self.digests.rollback();
        self.resumable.rollback();
        self.waits.rollback();
        self.directories.rollback();
        self.operations.rollback();
        self.captured.rollback();
        self.captured_generations.rollback();
        self.sources.rollback();
        self.rollback_cookies();
    }
}
