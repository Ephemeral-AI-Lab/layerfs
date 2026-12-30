//! The names a merge bound to other inodes, folder by folder.
//!
//! A file can replace another file at a name without its own inode changing
//! (a rename over an existing source file), so the time pass compares the
//! listings of every changed folder beside the changed inodes. The folders
//! are compared last deferred first, each before the folders deferred ahead
//! of it: where one inode is met twice, the later decision stands.
//!
//! Read one at a time, each folder costs a Store on PostgreSQL a round trip
//! for its listings and more for what its names bind. [`Ahead`] reads, for
//! the folders this walk comes to next, all of that together. It only reads:
//! every decision is made where the walk reaches the folder, in the same
//! order as without it.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::rc::Rc;

use super::branch_time::Edit;
use super::plan::codec::{put_entry, Cursor};
use super::workspace_time::File;
use crate::compare::bytes::same_contents;
use crate::compare::tree::{binding_changes, Held};
use crate::compare::{DifferenceWork, DIRECTORY_WINDOW};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::tree::entries::{EntryFacts, TreeTable};
use crate::filesystem::tree::pages::format::{CompactDirectory, Format};
use crate::object::inode_leaf::{InodeKind, InodeValue};
use crate::object::ObjectId;

/// Names whose inodes are read together.
const WINDOW: usize = 256;
/// Names after which one round reads no further folder. The last one adds at
/// most a page of names.
const ROUND_NAMES: usize = 1024;
/// Folders and names kept read. At either, a round reads only folders the walk
/// needs before all that is kept, and gives up as much of what it needs last:
/// it is read again later. Dropping more would read the same neighbours again
/// at every level of a deep tree.
const KEPT_FOLDERS: usize = 1024;
const KEPT_NAMES: usize = 4096;

/// A changed folder by its old and its new listing, which fix what
/// [`Ahead`] reads for it.
type Folder = (ObjectId, ObjectId);

/// A name bound to another inode: what it bound and what it binds.
struct Replaced {
    old: EntryFacts,
    new: EntryFacts,
    /// Whether both hold the same content; for a merge a Workspace installs
    /// its files decide that themselves, and this is false.
    same: bool,
}

impl Replaced {
    /// The folder below it to compare in turn: another folder took the name,
    /// with another listing.
    fn folder(&self) -> Option<Folder> {
        let [old, new] = [&self.old.value, &self.new.value];
        let folders = old.kind == InodeKind::Directory && new.kind == InodeKind::Directory;
        (folders && old.content_root != new.content_root)
            .then_some((old.content_root, new.content_root))
    }
}

/// What was read of a folder: its replaced names, `None` for a folder of more
/// than one page, which is read a window of names at a time where the walk
/// reaches it; and how many folders of the walk are known to need it.
/// Folders that hold links to the same files can have the same listings.
struct Read {
    names: Option<Rc<Vec<Replaced>>>,
    uses: usize,
    /// The round that read it, and its place there. The walk needs the later
    /// folders of a round after the earlier ones, and those of an early round
    /// mostly after those of a later one, which read what lies below.
    read: (u64, usize),
}

/// The folders read before the walk reaches them, at most [`KEPT_FOLDERS`]
/// with [`KEPT_NAMES`], plus one round.
struct Ahead {
    folders: HashMap<Folder, Read>,
    names: usize,
    /// Folders the next round asks for.
    round: usize,
    /// Rounds so far.
    rounds: u64,
}

impl Ahead {
    fn full(&self) -> bool {
        self.folders.len() >= KEPT_FOLDERS || self.names >= KEPT_NAMES
    }

    fn keep(&mut self, folder: Folder, uses: usize, at: usize, names: Option<Vec<Replaced>>) {
        self.names += names.as_ref().map_or(0, Vec::len);
        let (names, read) = (names.map(Rc::new), (self.rounds, at));
        self.folders.insert(folder, Read { names, uses, read });
    }

    /// Gives up `folders` folders with `names` names, the last ones needed.
    fn give_up(&mut self, folders: usize, names: usize) {
        let mut kept: Vec<_> = (self.folders.iter())
            .map(|(folder, read)| ((Reverse(read.read.0), read.read.1), *folder))
            .collect();
        kept.sort_unstable();
        let (mut given, mut given_names) = (0, 0);
        while given < folders || given_names < names {
            let Some(read) = kept.pop().and_then(|(_, last)| self.folders.remove(&last)) else {
                break;
            };
            given += 1;
            given_names += read.names.map_or(0, |names| names.len());
        }
        self.names -= given_names;
    }

    fn take(&mut self, folder: &Folder) -> Option<Rc<Vec<Replaced>>> {
        let read = self.folders.get_mut(folder)?;
        if read.uses > 1 {
            read.uses -= 1;
            return read.names.clone();
        }
        let names = self.folders.remove(folder)?.names?;
        self.names -= names.len();
        Some(names)
    }

    /// A round of folders the walk comes to next and that are not read yet,
    /// each with how often it was met: `first`, then the `deferred` ones.
    /// The walk enters the folders a read folder holds before it goes on. When
    /// full, only those it needs before every folder kept.
    fn unread(
        &self,
        first: Folder,
        mut deferred: impl Iterator<Item = ContentResult<Folder>>,
    ) -> ContentResult<Vec<(Folder, usize)>> {
        let mut unread: Vec<(Folder, usize)> = Vec::new();
        let mut asked = HashMap::new();
        let mut next = vec![first];
        while let Some(folder) = next.pop().map(Ok).or_else(|| deferred.next()).transpose()? {
            match (self.folders.get(&folder), asked.get(&folder)) {
                (Some(_), _) if self.full() => break,
                (Some(read), _) => {
                    let names = read.names.iter().flat_map(|names| names.iter());
                    next.extend(names.filter_map(Replaced::folder));
                }
                (None, Some(&at)) => {
                    let (_, uses): &mut (Folder, usize) = &mut unread[at];
                    *uses += 1;
                }
                (None, None) if unread.len() == self.round => break,
                (None, None) => {
                    asked.insert(folder, unread.len());
                    unread.push((folder, 1));
                }
            }
        }
        Ok(unread)
    }
}

/// The two listings of a deferred folder.
fn deferred_folder(row: &[u8]) -> ContentResult<Folder> {
    let mut row = Cursor(row);
    let (old, new) = (row.entry()?.value, row.entry()?.value);
    row.end()?;
    Ok((old.content_root, new.content_root))
}

impl Edit<'_, '_, '_, '_> {
    pub(super) fn defer_names(
        &mut self,
        old_serial: u64,
        old: InodeValue,
        serial: u64,
        new: InodeValue,
    ) -> ContentResult<()> {
        let mut row = Vec::new();
        put_entry(
            &mut row,
            &EntryFacts {
                serial: old_serial,
                value: old,
            },
        );
        put_entry(&mut row, &EntryFacts { serial, value: new });
        self.directories.push(self.spill, row)
    }

    /// Compares the names of every directory deferred, and of those they
    /// defer in turn.
    pub(super) fn replaced(&mut self, before: &TreeTable, after: &TreeTable) -> ContentResult<()> {
        let mut ahead = Ahead {
            folders: HashMap::new(),
            names: 0,
            round: DIRECTORY_WINDOW,
            rounds: 0,
        };
        while let Some(row) = self.directories.pop(self.spill)? {
            let folder = deferred_folder(&row)?;
            if !ahead.folders.contains_key(&folder) {
                self.read_ahead(&mut ahead, before, after, folder)?;
            }
            match ahead.take(&folder) {
                Some(names) => self.replacements(&names)?,
                None => self.replaced_names(before, after, folder)?,
            }
        }
        Ok(())
    }

    /// Reads `first`, which the walk stands at, with the folders after it.
    fn read_ahead(
        &self,
        ahead: &mut Ahead,
        before: &TreeTable,
        after: &TreeTable,
        first: Folder,
    ) -> ContentResult<()> {
        let deferred = self.directories.held().iter().rev();
        let folders = ahead.unread(first, deferred.map(|row| deferred_folder(row)))?;
        let mut ids: Vec<ObjectId> = (folders.iter())
            .flat_map(|((old, new), _)| [*old, *new])
            .collect();
        ids.sort_unstable();
        ids.dedup();
        let held = Held::read(self.reader, &ids)?;
        let (mut read, mut bound) = (Vec::new(), Vec::new());
        // What a round reads of folders it does not come to is read again:
        // the next one asks for as many as this one came to.
        ahead.round = DIRECTORY_WINDOW.min(ahead.round * 2);
        for (index, (folder, uses)) in folders.into_iter().enumerate() {
            if bound.len() >= ROUND_NAMES {
                ahead.round = index;
                break;
            }
            let mut large = false;
            for id in [folder.0, folder.1] {
                let page = held.page(&id).ok_or(ContentError::MissingObject)?;
                large |= CompactDirectory::decode(page)?.level > 0;
            }
            if large {
                read.push((folder, uses, None));
                continue;
            }
            let start = bound.len();
            binding_changes(
                &held,
                Some(folder.0),
                Some(folder.1),
                &mut DifferenceWork::default(),
                |_, old, new| {
                    bound.extend(old.zip(new));
                    Ok(())
                },
            )?;
            read.push((folder, uses, Some(bound.len() - start)));
        }
        let mut names = Vec::with_capacity(bound.len());
        for window in bound.chunks(WINDOW) {
            names.extend(self.bound(before, after, window)?);
        }
        let mut names = names.into_iter();
        // The first one is used at once.
        if ahead.full() && read.len() > 1 {
            ahead.give_up(read.len(), names.len());
        }
        ahead.rounds += 1;
        for (at, (folder, uses, count)) in read.into_iter().enumerate() {
            let names = count.map(|count| names.by_ref().take(count).collect());
            ahead.keep(folder, uses, at, names);
        }
        Ok(())
    }

    /// The names of one folder of any size, compared in windows.
    fn replaced_names(
        &mut self,
        before: &TreeTable,
        after: &TreeTable,
        (old, new): Folder,
    ) -> ContentResult<()> {
        let mut window = Vec::new();
        binding_changes(
            self.reader,
            Some(old),
            Some(new),
            &mut DifferenceWork::default(),
            |_, old, new| {
                window.extend(old.zip(new));
                if window.len() == WINDOW {
                    let names = self.bound(before, after, &window)?;
                    window.clear();
                    self.replacements(&names)?;
                }
                Ok(())
            },
        )?;
        let names = self.bound(before, after, &window)?;
        self.replacements(&names)
    }

    /// What each name bound and binds, from its two serials.
    fn bound(
        &self,
        before: &TreeTable,
        after: &TreeTable,
        serials: &[(u64, u64)],
    ) -> ContentResult<Vec<Replaced>> {
        let (left, right): (Vec<u64>, Vec<u64>) = serials.iter().copied().unzip();
        let left = before.values(self.reader, &left)?;
        let right = after.values(self.reader, &right)?;
        let mut pairs = Vec::with_capacity(serials.len());
        for pair in left.into_iter().zip(right) {
            let (Some(old), Some(new)) = pair else {
                return Err(ContentError::InvalidRecord("merge time binding"));
            };
            pairs.push((old, new));
        }
        let same = match self.files {
            Some(_) => vec![false; pairs.len()],
            None => same_contents(self.reader, &pairs, self.timing)?,
        };
        Ok((serials.iter().zip(pairs).zip(same))
            .map(|((&(was, serial), (old, new)), same)| Replaced {
                old: EntryFacts {
                    serial: was,
                    value: old,
                },
                new: EntryFacts { serial, value: new },
                same,
            })
            .collect())
    }

    /// Decides the names of one folder, in their order.
    fn replacements(&mut self, names: &[Replaced]) -> ContentResult<()> {
        for window in names.chunks(WINDOW) {
            if let Some(files) = &mut self.files {
                files.count(0, window.len())?;
            }
            for name in window {
                self.replacement(name)?;
            }
        }
        Ok(())
    }

    fn replacement(&mut self, name: &Replaced) -> ContentResult<()> {
        let (old, new) = (name.old.value, name.new.value);
        let serial = name.new.serial;
        if new.kind == InodeKind::Directory {
            if name.folder().is_some() {
                self.defer_names(name.old.serial, old, serial, new)?;
            } else if old.kind == InodeKind::Directory && self.keep_replacement_time {
                // Another directory with the same listing replaced it:
                // like a same-bytes file, keep the time seen on main.
                let prior = self.metadata(&old)?;
                let time = (prior.mtime_seconds, prior.mtime_nanoseconds);
                self.set_time(serial, new, time)?;
            }
        } else if self.files.is_some() {
            self.note(File {
                serial,
                was: name.old.serial,
                old: Some(old),
                new,
                replaced: true,
            })?;
        } else if !name.same {
            self.record_changed(serial, new);
        } else if self.keep_replacement_time && new.namespace_ref_count == 1 {
            // This is the inode's only path. Override its provisional
            // stamp with the time seen at the same path on main.
            self.keep_time(serial, old, new)?;
        }
        Ok(())
    }
}
