//! The kernel's own names of the regular files a writeback mount references.
//!
//! A writeback mount's drain opens each file open for writing through the
//! mount by a name the kernel itself gave it: its kernel name chain.
//! Directories keep theirs in the retained parents (`directory.rs`); for a
//! regular file the mount records here every `(parent, name)` the kernel
//! received it under: at LOOKUP, READDIRPLUS, CREATE, MKNOD and LINK. A
//! rename moves the name, an unlink or a rename over it removes it (only
//! that one name of a hard-linked file), and the file's last kernel
//! reference (FORGET or reclaim) removes them all. The set follows what the
//! kernel references, never the tree; only a writeback mount records it.
//!
//! The record is kept small, since it grows with every file the kernel
//! references: per file one map entry holding one packed allocation of its
//! `(parent, name)` pairs (several only for a hard-linked file), changed in
//! place with an undo log of its own, and no index by name. A published binding change finds the files that held the
//! name among the serials its own job changed or bound (an unlink and a
//! rename over a file change the file's link count). A name that went stale
//! another way (an installed merge rebinding it) is harmless: every walk
//! checks the file it reaches, and invalidating a stale entry only makes
//! the kernel look the name up again.
use crate::{db::integer, KernelMount, Overlay, OverlayResult};
use std::collections::BTreeMap;

/// One file's names, each as its components from the mount root.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct KernelNames {
    pub serial: u64,
    pub paths: Vec<Vec<Vec<u8>>>,
}

/// Entries to invalidate: `(parent serial, name)`.
pub type KernelEntries = Vec<(u64, Vec<u8>)>;

/// The longest name recorded: a longer one is left out (the drain then
/// names the file from the live view).
const NAME_BYTES: usize = u8::MAX as usize;

/// The names one regular file was given, packed in one allocation: each
/// `(parent, name)` as the parent serial (8 bytes, little endian), the
/// name's length (1 byte) and its bytes. Empty (no allocation) between a
/// rename's removal of the old name and its binding of the new one.
#[derive(Default)]
pub(crate) struct FileNames(Box<[u8]>);

impl FileNames {
    fn iter(&self) -> impl Iterator<Item = (u64, &[u8])> {
        let mut rest = &self.0[..];
        std::iter::from_fn(move || {
            let (parent, tail) = rest.split_first_chunk::<8>()?;
            let (&length, tail) = tail.split_first()?;
            let (name, tail) = tail.split_at_checked(usize::from(length))?;
            rest = tail;
            Some((u64::from_le_bytes(*parent), name))
        })
    }
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    fn len(&self) -> usize {
        self.iter().count()
    }
    fn position(&self, parent: u64, name: &[u8]) -> Option<usize> {
        self.iter()
            .position(|(at, held)| at == parent && held == name)
    }
    /// Rebuilds the packed names with `entry` at `index` (at the end past
    /// it), or without the one at `index` when `entry` is `None`; returns
    /// the one left out.
    fn rebuild(&mut self, index: usize, entry: Option<(u64, &[u8])>) -> Option<(u64, Box<[u8]>)> {
        let grows = entry.map_or(0, |(_, name)| 9 + name.len());
        let mut packed = Vec::with_capacity(self.0.len() + grows);
        let put = |packed: &mut Vec<u8>, parent: u64, name: &[u8]| {
            packed.extend_from_slice(&parent.to_le_bytes());
            packed.push(name.len() as u8);
            packed.extend_from_slice(name);
        };
        let mut removed = None;
        let mut count = 0;
        for (at, (parent, name)) in self.iter().enumerate() {
            count = at + 1;
            match entry {
                Some((new, added)) if at == index => {
                    put(&mut packed, new, added);
                    put(&mut packed, parent, name);
                }
                None if at == index => removed = Some((parent, name.into())),
                _ => put(&mut packed, parent, name),
            }
        }
        if let Some((new, added)) = entry.filter(|_| index >= count) {
            put(&mut packed, new, added);
        }
        self.0 = packed.into_boxed_slice();
        removed
    }
}

/// How to undo one change of the names table.
enum NameUndo {
    /// The file had no entry.
    Created(u64),
    /// A name went in last.
    Pushed(u64),
    /// This name left this position.
    Removed(u64, usize, u64, Box<[u8]>),
    /// The whole entry left.
    Forgot(u64, FileNames),
}

/// The names by serial, journaled with the rest of the open state.
#[derive(Default)]
pub(crate) struct NameTable {
    pub rows: BTreeMap<u64, FileNames>,
    undo: Vec<NameUndo>,
}

impl NameTable {
    pub fn commit(&mut self) {
        self.undo.clear();
    }
    pub fn rollback(&mut self) {
        while let Some(undo) = self.undo.pop() {
            match undo {
                NameUndo::Created(serial) => {
                    self.rows.remove(&serial);
                }
                NameUndo::Pushed(serial) => {
                    if let Some(held) = self.rows.get_mut(&serial) {
                        let last = held.len().saturating_sub(1);
                        held.rebuild(last, None);
                    }
                }
                NameUndo::Removed(serial, index, parent, name) => {
                    if let Some(held) = self.rows.get_mut(&serial) {
                        held.rebuild(index, Some((parent, &name)));
                    }
                }
                NameUndo::Forgot(serial, held) => {
                    self.rows.insert(serial, held);
                }
            }
        }
    }
    /// Adds `name` in `parent` to `serial`'s names; `create` makes its
    /// entry when it has none.
    fn add(&mut self, serial: u64, parent: u64, name: &[u8], create: bool) {
        if name.len() > NAME_BYTES {
            return;
        }
        match self.rows.get_mut(&serial) {
            Some(held) => {
                if held.position(parent, name).is_none() {
                    held.rebuild(usize::MAX, Some((parent, name)));
                    self.undo.push(NameUndo::Pushed(serial));
                }
            }
            None if create => {
                let mut held = FileNames::default();
                held.rebuild(0, Some((parent, name)));
                self.rows.insert(serial, held);
                self.undo.push(NameUndo::Created(serial));
            }
            None => {}
        }
    }
    /// Removes `name` in `parent` from `serial`'s names. The file keeps its
    /// (maybe empty) entry while the kernel references it: a rename removes
    /// the old name and binds the new one in either order, and the new one
    /// is recorded because the entry exists.
    fn drop_name(&mut self, serial: u64, parent: u64, name: &[u8]) {
        let Some(held) = self.rows.get_mut(&serial) else {
            return;
        };
        if let Some(index) = held.position(parent, name) {
            if let Some((parent, name)) = held.rebuild(index, None) {
                self.undo
                    .push(NameUndo::Removed(serial, index, parent, name));
            }
        }
    }
    fn forget(&mut self, serial: u64) {
        if let Some(held) = self.rows.remove(&serial) {
            self.undo.push(NameUndo::Forgot(serial, held));
        }
    }
}

impl Overlay {
    /// Records `name` in `parent` for the regular file `serial` when `mount`
    /// records names.
    pub(crate) fn note_kernel_name(
        &self,
        mount: KernelMount,
        serial: u64,
        parent: u64,
        name: &[u8],
    ) -> OverlayResult<()> {
        let mut open = self.open.borrow_mut();
        if open.naming.rows.get(&()) != Some(&mount.owner) {
            return Ok(());
        }
        integer(serial)?;
        integer(parent)?;
        open.names.add(serial, parent, name, true);
        Ok(())
    }
    /// A published binding of `name` in `parent` (`Some` serial, or `None`
    /// for a removed one) in a job that changed or bound `holders`: a
    /// holder other than the target loses the name, and a target with
    /// recorded names gains it. Nothing without a mount that records names.
    pub(crate) fn rebind_kernel_name(
        &self,
        parent: u64,
        name: &[u8],
        target: Option<u64>,
        holders: &[u64],
    ) {
        let mut open = self.open.borrow_mut();
        if open.naming.rows.is_empty() {
            return;
        }
        for &holder in holders {
            if Some(holder) != target {
                open.names.drop_name(holder, parent, name);
            }
        }
        if let Some(serial) = target {
            open.names.add(serial, parent, name, false);
        }
    }
    /// Removes every name of `serial`: the kernel no longer references it.
    pub(crate) fn forget_kernel_names(&self, serial: u64) {
        self.open.borrow_mut().names.forget(serial);
    }
    /// The names of each of `serials` that has one, as component chains
    /// from the attached mount's root: each step is the retained parent of
    /// a directory the kernel knows. A name whose chain misses a step is
    /// left out. Empty without a live mount that records names. The work
    /// follows the names and their depth, never the tree.
    pub fn kernel_names(&self, serials: &[u64]) -> OverlayResult<Vec<KernelNames>> {
        self.available()?;
        let open = self.open.borrow();
        let mount = match open.mount {
            Some((mount, false)) if open.naming.rows.get(&()) == Some(&mount.owner) => mount,
            _ => return Ok(Vec::new()),
        };
        // A chain longer than the retained parents has a cycle.
        let steps = open.parents.rows.len() + 1;
        let mut found = Vec::new();
        for &serial in serials {
            let Some(held) = open.names.rows.get(&serial) else {
                continue;
            };
            let mut paths = Vec::new();
            'names: for (parent, name) in held.iter() {
                let mut components = vec![name.to_vec()];
                let mut at = parent;
                while at != mount.root {
                    if components.len() > steps {
                        continue 'names;
                    }
                    match open.parents.rows.get(&at) {
                        Some(row) if row.owner == mount.owner => {
                            components.push(row.name.to_vec());
                            at = row.parent;
                        }
                        _ => continue 'names,
                    }
                }
                components.reverse();
                paths.push(components);
            }
            found.push(KernelNames { serial, paths });
        }
        Ok(found)
    }
    /// The `(parent, name)` entries whose invalidation lets the kernel
    /// release `serials`: every name it gave each. `None` when one of them
    /// is open through the mount (a descriptor or a mapping holds it, so no
    /// invalidation releases it) or has no recorded name, or without a
    /// live mount that records names.
    pub fn kernel_release_entries(&self, serials: &[u64]) -> OverlayResult<Option<KernelEntries>> {
        self.available()?;
        let open = self.open.borrow();
        let mount = match open.mount {
            Some((mount, false)) if open.naming.rows.get(&()) == Some(&mount.owner) => mount,
            _ => return Ok(None),
        };
        let wanted: std::collections::BTreeSet<u64> = serials.iter().copied().collect();
        if open
            .files
            .values()
            .any(|(file, (owner, _))| *owner == mount.owner && wanted.contains(&file.serial))
        {
            return Ok(None);
        }
        let mut entries = Vec::new();
        for serial in serials {
            match open.names.rows.get(serial) {
                Some(held) if !held.is_empty() => {
                    entries.extend(held.iter().map(|(parent, name)| (parent, name.to_vec())))
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(entries))
    }
}
