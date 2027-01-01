//! The kernel's own names of what a mount references and is no directory.
//!
//! What changed in the Workspace is listed by them (`namespace/places.rs`).
//! And a writeback mount's drain opens each file open for writing through the
//! mount by a name the kernel itself gave it: its kernel name chain.
//! Directories keep theirs in the retained parents (`directory.rs`); for a
//! file, and but for a writeback mount anything else, the mount records here
//! every `(parent, name)` the kernel received it under: at LOOKUP, READDIRPLUS, CREATE, MKNOD and LINK. A
//! rename moves the name, an unlink or a rename over it removes it (only
//! that one name of a hard-linked file), and the file's last kernel
//! reference (FORGET or reclaim) removes them all. The set follows what the
//! kernel references, never the tree.
//!
//! A file starts with one packed name and promotes to an ordered set on its
//! second distinct alias. The set belongs only to that file's kernel
//! references and has no reverse index across files. A published binding
//! change finds the files that held the name among the serials its own job
//! changed or bound (an unlink and a rename over a file change the file's
//! link count). One that an installed merge moved follows right after the
//! install. Until then no change is named, a walk checks the file it reaches,
//! and invalidating a stale entry only makes the kernel look it up again.
use crate::{db::integer, open::OpenDisposals, KernelMount, Overlay, OverlayError, OverlayResult};
use std::collections::{BTreeMap, BTreeSet};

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

/// Packs the parent (in comparison order) and the raw name. A temporary
/// key lets duplicate checks and deletions borrow from the stack.
fn packed_name<'a>(
    key: &'a mut [u8; 8 + NAME_BYTES],
    parent: u64,
    name: &[u8],
) -> Option<&'a [u8]> {
    let key = key.get_mut(..8 + name.len())?;
    key[..8].copy_from_slice(&parent.to_be_bytes());
    key[8..].copy_from_slice(name);
    Some(key)
}

/// Longest name stored inline inside `FileNames` without heap allocation.
const INLINE_NAME_BYTES: usize = 14;

fn pack_box(parent: u64, name: &[u8]) -> Box<[u8]> {
    let mut out = Vec::with_capacity(8 + name.len());
    out.extend_from_slice(&parent.to_be_bytes());
    out.extend_from_slice(name);
    out.into_boxed_slice()
}

/// Names up to `INLINE_NAME_BYTES` live inline (`len == 0` is the empty
/// tombstone) with zero heap allocation; longer single names use `Small`,
/// and a second distinct alias promotes to `Many`.
pub(crate) enum FileNames {
    Inline {
        len: u8,
        name: [u8; INLINE_NAME_BYTES],
        parent: u64,
    },
    Small(Box<[u8]>),
    // Boxing the set keeps it the same size as the compact variant.
    #[allow(clippy::box_collection)]
    Many(Box<BTreeSet<Box<[u8]>>>),
}
const _: () = assert!(std::mem::size_of::<FileNames>() == 24);

impl FileNames {
    const EMPTY: Self = Self::Inline {
        len: 0,
        name: [0; INLINE_NAME_BYTES],
        parent: 0,
    };
    fn pack_inline(parent: u64, name: &[u8]) -> Self {
        let mut buf = [0u8; INLINE_NAME_BYTES];
        buf[..name.len()].copy_from_slice(name);
        Self::Inline {
            len: name.len() as u8,
            name: buf,
            parent,
        }
    }
    fn single_from_box(key: Box<[u8]>) -> Self {
        if key.is_empty() {
            return Self::EMPTY;
        }
        if let Some((parent, name)) = key.split_first_chunk::<8>() {
            if !name.is_empty() && name.len() <= INLINE_NAME_BYTES {
                return Self::pack_inline(u64::from_be_bytes(*parent), name);
            }
        }
        Self::Small(key)
    }
    fn pair(first: Box<[u8]>, second: Box<[u8]>) -> Self {
        Self::Many(Box::new(BTreeSet::from([first, second])))
    }
    pub(crate) fn iter(&self) -> impl Iterator<Item = (u64, &[u8])> {
        let (inline, small, many) = match self {
            Self::Inline { len, name, parent } => {
                let item = (*len != 0).then_some((*parent, &name[..usize::from(*len)]));
                (item, None, None)
            }
            Self::Small(key) => (None, Some(key.as_ref()), None),
            Self::Many(keys) => (None, None, Some(keys.as_ref())),
        };
        inline.into_iter().chain(
            small
                .into_iter()
                .chain(
                    many.into_iter()
                        .flat_map(|keys| keys.iter().map(Box::as_ref)),
                )
                .filter_map(|key| {
                    let (parent, name) = key.split_first_chunk::<8>()?;
                    Some((u64::from_be_bytes(*parent), name))
                }),
        )
    }
    fn is_empty(&self) -> bool {
        match self {
            Self::Inline { len, .. } => *len == 0,
            Self::Small(key) => key.is_empty(),
            Self::Many(keys) => keys.is_empty(),
        }
    }
}

/// How to undo one change of the names table.
enum NameUndo {
    /// The file had no entry.
    Created(u64),
    /// An empty tombstone slot was filled.
    ReplacedEmpty(u64),
    /// A single-name slot was promoted to two aliases (`true`: added key is last).
    Promoted(u64, bool),
    /// One alias joined an already promoted set.
    Added(u64, Box<[u8]>),
    /// One alias left.
    Removed(u64, Box<[u8]>),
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
    pub fn commit(&mut self, disposals: &mut OpenDisposals) {
        const UNDO_RETAIN_CAP: usize = 128;
        for undo in self.undo.drain(..) {
            if let NameUndo::Forgot(_, names @ FileNames::Many(_)) = undo {
                disposals.alias_sets.push(names);
            }
        }
        if self.undo.capacity() > UNDO_RETAIN_CAP {
            self.undo.shrink_to(UNDO_RETAIN_CAP);
        }
    }
    pub fn rollback(&mut self) {
        while let Some(undo) = self.undo.pop() {
            match undo {
                NameUndo::Created(serial) => {
                    self.rows.remove(&serial);
                }
                NameUndo::ReplacedEmpty(serial) => {
                    if let Some(names) = self.rows.get_mut(&serial) {
                        *names = FileNames::EMPTY;
                    }
                }
                NameUndo::Promoted(serial, added_is_last) => {
                    if let Some(entry) = self.rows.get_mut(&serial) {
                        if let FileNames::Many(names) = entry {
                            if added_is_last {
                                names.pop_last();
                            } else {
                                names.pop_first();
                            }
                            debug_assert_eq!(names.len(), 1);
                            if let Some(survivor) = names.pop_first() {
                                *entry = FileNames::single_from_box(survivor);
                            }
                        }
                    }
                }
                NameUndo::Added(serial, key) => {
                    if let Some(FileNames::Many(names)) = self.rows.get_mut(&serial) {
                        names.remove(key.as_ref());
                    }
                }
                NameUndo::Removed(serial, key) => {
                    if let Some(names) = self.rows.get_mut(&serial) {
                        match names {
                            FileNames::Inline { len: 0, .. } => {
                                *names = FileNames::single_from_box(key);
                            }
                            FileNames::Inline {
                                len,
                                name: held_name,
                                parent: held_parent,
                            } => {
                                let first = pack_box(*held_parent, &held_name[..usize::from(*len)]);
                                *names = FileNames::pair(first, key);
                            }
                            FileNames::Small(name) if name.is_empty() => {
                                *names = FileNames::single_from_box(key);
                            }
                            FileNames::Small(name) => {
                                *names = FileNames::pair(std::mem::take(name), key);
                            }
                            FileNames::Many(names) => {
                                names.insert(key);
                            }
                        }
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
    pub(crate) fn add(&mut self, serial: u64, parent: u64, name: &[u8], create: bool) {
        if name.len() > NAME_BYTES {
            return;
        }
        let single = || {
            if !name.is_empty() && name.len() <= INLINE_NAME_BYTES {
                FileNames::pack_inline(parent, name)
            } else {
                FileNames::Small(pack_box(parent, name))
            }
        };
        match self.rows.get_mut(&serial) {
            Some(names) => match names {
                FileNames::Inline { len: 0, .. } => {
                    *names = single();
                    self.undo.push(NameUndo::ReplacedEmpty(serial));
                }
                FileNames::Inline {
                    len,
                    name: held_name,
                    parent: held_parent,
                } => {
                    let held_slice = &held_name[..usize::from(*len)];
                    if *held_parent == parent && held_slice == name {
                        return;
                    }
                    let added_is_last = (parent, name) > (*held_parent, held_slice);
                    let first = pack_box(*held_parent, held_slice);
                    let second = pack_box(parent, name);
                    *names = FileNames::pair(first, second);
                    self.undo.push(NameUndo::Promoted(serial, added_is_last));
                }
                FileNames::Small(held) if held.is_empty() => {
                    *names = single();
                    self.undo.push(NameUndo::ReplacedEmpty(serial));
                }
                FileNames::Small(held) => {
                    let mut packed = [0; 8 + NAME_BYTES];
                    let Some(key) = packed_name(&mut packed, parent, name) else {
                        return;
                    };
                    if held.as_ref() == key {
                        return;
                    }
                    let added_is_last = key > held.as_ref();
                    *names = FileNames::pair(std::mem::take(held), key.into());
                    self.undo.push(NameUndo::Promoted(serial, added_is_last));
                }
                FileNames::Many(aliases) => {
                    let mut packed = [0; 8 + NAME_BYTES];
                    let Some(key) = packed_name(&mut packed, parent, name) else {
                        return;
                    };
                    if !aliases.contains(key) {
                        aliases.insert(key.into());
                        self.undo.push(NameUndo::Added(serial, key.into()));
                    }
                }
            },
            None if create => {
                self.rows.insert(serial, single());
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
        if name.len() > NAME_BYTES {
            return;
        }
        let Some(names) = self.rows.get_mut(&serial) else {
            return;
        };
        let removed = match names {
            FileNames::Inline {
                len,
                name: held_name,
                parent: held_parent,
            } if *len != 0 && *held_parent == parent && &held_name[..usize::from(*len)] == name => {
                let key = pack_box(parent, name);
                *names = FileNames::EMPTY;
                Some(key)
            }
            FileNames::Small(held) if !held.is_empty() => {
                let mut packed = [0; 8 + NAME_BYTES];
                let Some(key) = packed_name(&mut packed, parent, name) else {
                    return;
                };
                if held.as_ref() == key {
                    let before = std::mem::replace(held, Box::new([]));
                    *names = FileNames::EMPTY;
                    Some(before)
                } else {
                    None
                }
            }
            FileNames::Many(aliases) => {
                let mut packed = [0; 8 + NAME_BYTES];
                let Some(key) = packed_name(&mut packed, parent, name) else {
                    return;
                };
                let removed = aliases.take(key);
                if aliases.len() == 1 {
                    let survivor = aliases.pop_first().expect("the one surviving alias");
                    *names = FileNames::single_from_box(survivor);
                }
                removed
            }
            _ => None,
        };
        if let Some(key) = removed {
            self.undo.push(NameUndo::Removed(serial, key));
        }
    }
    pub(crate) fn forget(&mut self, serial: u64) {
        if let Some(held) = self.rows.remove(&serial) {
            self.undo.push(NameUndo::Forgot(serial, held));
        }
    }
}

impl Overlay {
    /// Records `name` in `parent` for `serial` of `mount`, which is no folder.
    /// A writeback mount takes what is recorded for `regular` files alone
    /// ([`Self::kernel_referenced_since`]).
    pub(crate) fn note_kernel_name(
        &self,
        mount: KernelMount,
        (serial, regular): (u64, bool),
        parent: u64,
        name: &[u8],
    ) -> OverlayResult<()> {
        let mut open = self.open.borrow_mut();
        open.held_mount(mount.owner).ok_or(OverlayError::Stale)?;
        if !regular && open.naming.rows.contains_key(&()) {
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
    /// recorded names gains it. Nothing without a mount.
    pub(crate) fn rebind_kernel_name(
        &self,
        parent: u64,
        name: &[u8],
        target: Option<u64>,
        holders: &[u64],
    ) {
        let mut open = self.open.borrow_mut();
        if open.mount.is_none() {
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
