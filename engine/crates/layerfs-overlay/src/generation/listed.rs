//! What a Commit would take, each change with its path, from local rows alone.
//!
//! A changed name is one change: a whiteout over a name the base binds is
//! removed, a name the base did not bind is added, one the base binds to
//! another inode is modified; a folder renamed or removed is that one change.
//! A changed inode the base holds is modified; a folder is when its mode
//! differs. A row that is no change is none: an inode made and unbound again,
//! a name bound to the inode it had, a folder with the mode it had.
//!
//! The path comes from the kept names (`namespace/places.rs`). A change that
//! has no name here any more is counted, never named by a guess: its file was
//! changed by one hard link, which is gone, and no other was ever looked up.
//!
//! The names that a removed folder held are listed where the base had it, which
//! the changed row of that name still says. But that path can be taken again:
//! the folder was made anew, or another one was moved there. A name that is
//! there now was not removed; one that only the base could tell of is counted
//! as not named.
use super::changed::ChangedName;
use crate::{
    db::{integer, unsigned},
    inode::optional_serial,
    namespace::places::Place,
    sql, InodeKind, Overlay, OverlayError, OverlayResult, StatementKind, WorkspaceState,
};
use std::collections::{btree_map::Entry, BTreeMap};

/// Deepest path followed: folders seen at different times can form a circle.
const DEPTH: usize = 4096;

/// Where a list goes on: after one changed name, or, every name read, after
/// one changed inode (0 is before the first).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChangePosition {
    Name(u64, Vec<u8>),
    Inode(u64),
}
/// One change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedChange {
    /// `added`, `modified` or `removed`.
    pub change: &'static str,
    pub folder: bool,
    /// Its path; of a changed file, each one known.
    pub paths: Vec<String>,
    /// Paths of a changed file that are changes of their own.
    pub listed: Vec<String>,
    /// Whether the file has a link more than these.
    pub more: bool,
}
/// One window of [`Overlay::listed_changes`].
#[derive(Clone, Debug, Default)]
pub struct ListedChanges {
    pub changes: Vec<ListedChange>,
    /// Whether a change has no name here, or none that is sure now.
    pub unnamed: bool,
    /// The rows it read: none when there are no more.
    pub rows: usize,
    pub next: Option<ChangePosition>,
}
/// What one window has found out about folders: the path of each, and for a
/// removed one what has or had its place, none when only the base could tell.
#[derive(Default)]
struct Seen {
    paths: BTreeMap<u64, Option<String>>,
    there: BTreeMap<u64, Option<Vec<u64>>>,
}

impl Overlay {
    /// The changes of at most `rows` rows after `from`, names first. It reads
    /// rows and memory only.
    pub fn listed_changes(
        &self,
        from: Option<&ChangePosition>,
        rows: usize,
    ) -> OverlayResult<ListedChanges> {
        let state = self.live()?;
        let mut found = ListedChanges::default();
        let mount = self.open.borrow().mount;
        // No name is known without a mount, and none is sure while the moves
        // of an installed merge are not followed yet.
        let Some((mount, _)) = mount.filter(|_| !self.unfollowed.get()) else {
            found.unnamed = state.uncommitted() != (0, 0);
            return Ok(found);
        };
        let root = mount.root_serial();
        let mut seen = Seen::default();
        seen.paths.insert(root, Some(String::new()));
        let mut after = 0;
        let name = match from {
            Some(ChangePosition::Name(parent, name)) => Some((*parent, name.as_slice())),
            Some(ChangePosition::Inode(serial)) => {
                after = *serial;
                None
            }
            None => None,
        };
        if !matches!(from, Some(ChangePosition::Inode(_))) {
            let names = self.changed_names(name, rows)?;
            if let Some((last, ..)) = names.last() {
                found.next = Some(ChangePosition::Name(last.parent, last.name.clone()));
                found.rows = names.len();
                for name in &names {
                    self.list_name((&state, root), name, &mut seen, &mut found)?;
                }
                return Ok(found);
            }
        }
        let inodes = self.changed_inodes(after, rows)?;
        found.rows = inodes.len();
        found.next = (inodes.last()).map(|(last, _)| ChangePosition::Inode(last.serial));
        for (inode, lower_mode) in &inodes {
            let folder = inode.kind == InodeKind::Directory;
            let created = inode.born > state.installed as u64;
            let removed = inode.nlink == 0 && inode.serial != root;
            if created || removed || (folder && inode.mode == *lower_mode) {
                continue;
            }
            let mut change = ListedChange {
                change: "modified",
                folder,
                paths: Vec::new(),
                listed: Vec::new(),
                more: false,
            };
            if inode.serial == root {
                change.paths.push("/".to_owned());
            }
            for (parent, name) in self.places(inode.serial)? {
                if inode.serial == root {
                    break;
                }
                let list = match self.name_change(&state, parent, &name)? {
                    None => &mut change.paths,
                    Some((Some(now), had)) if now == inode.serial => {
                        if had == now {
                            &mut change.paths
                        } else {
                            &mut change.listed
                        }
                    }
                    Some(_) => continue,
                };
                if let Some(path) = self.path_of(&state, parent, &name, &mut seen)? {
                    list.push(path);
                }
            }
            let known = change.paths.len() + change.listed.len();
            change.more = !folder && (known as u64) < inode.nlink;
            if known == 0 {
                found.unnamed = true;
            } else {
                found.changes.push(change);
            }
        }
        Ok(found)
    }
    fn list_name(
        &self,
        (state, root): (&WorkspaceState, u64),
        (entry, kind, had): &ChangedName,
        seen: &mut Seen,
        found: &mut ListedChanges,
    ) -> OverlayResult<()> {
        // A name that binds what it did: that inode's own row tells the rest.
        if entry.serial == *had {
            return Ok(());
        }
        let folder = match (kind, entry.serial.or(*had)) {
            (Some(kind), _) => *kind == InodeKind::Directory,
            (None, Some(serial)) => match self.row_of(state, serial)? {
                Some((kind, _)) => kind == InodeKind::Directory,
                None => self.placed_folder(serial)?,
            },
            (None, None) => false,
        };
        let change = match (entry.serial, had) {
            (Some(_), Some(_)) => "modified",
            (Some(_), None) => "added",
            (None, _) => match self.taken(state, root, (entry.parent, &entry.name), seen)? {
                Some(false) => "removed",
                Some(true) => return Ok(()),
                None => {
                    found.unnamed = true;
                    return Ok(());
                }
            },
        };
        match self.path_of(state, entry.parent, &entry.name, seen)? {
            Some(path) => found.changes.push(ListedChange {
                change,
                folder,
                paths: vec![path],
                listed: Vec::new(),
                more: false,
            }),
            None => found.unnamed = true,
        }
        Ok(())
    }
    /// The path of `name` in `folder`; none when a folder above has no place.
    fn path_of(
        &self,
        state: &WorkspaceState,
        folder: u64,
        name: &[u8],
        seen: &mut Seen,
    ) -> OverlayResult<Option<String>> {
        let (mut chain, mut at) = (Vec::new(), folder);
        let mut path = loop {
            if let Some(known) = seen.paths.get(&at) {
                break known.clone();
            }
            let place = self.place_of(state, at)?;
            let Some((parent, name)) = place.filter(|_| chain.len() < DEPTH) else {
                chain.push((at, Vec::new()));
                break None;
            };
            chain.push((at, name));
            at = parent;
        };
        for (folder, name) in chain.into_iter().rev() {
            path = path.map(|above| format!("{above}/{}", String::from_utf8_lossy(&name)));
            seen.paths.insert(folder, path.clone());
        }
        Ok(path.map(|above| format!("{above}/{}", String::from_utf8_lossy(name))))
    }
    /// The one place of a folder. One that was removed after it had been moved
    /// has the place that the base binds it to.
    fn place_of(&self, state: &WorkspaceState, folder: u64) -> OverlayResult<Option<Place>> {
        let row = self.row_of(state, folder)?;
        if row.is_some_and(|(_, links)| links == 0) {
            for (parent, name) in self.kept_places(sql::PLACES_EVER, folder)? {
                let change = self.name_change(state, parent, &name)?;
                if change.is_some_and(|(_, had)| had == folder) {
                    return Ok(Some((parent, name)));
                }
            }
        }
        Ok(self.places(folder)?.pop())
    }
    /// The kind and the link count that the rows of `serial` give it.
    fn row_of(
        &self,
        state: &WorkspaceState,
        serial: u64,
    ) -> OverlayResult<Option<(InodeKind, u64)>> {
        let serial = integer(serial)?;
        if let Some(inode) = self.orphan_inode(serial)? {
            return Ok(Some((inode.kind, inode.nlink)));
        }
        let rows = self.layers(serial, state.active.0, state.installed)?;
        Ok(rows.first().map(|row| (row.kind, row.nlink)))
    }
    /// What a changed name binds now, and what it did in the base; none for a
    /// name without a changed row.
    pub(crate) fn name_change(
        &self,
        state: &WorkspaceState,
        parent: u64,
        name: &[u8],
    ) -> OverlayResult<Option<(Option<u64>, u64)>> {
        let parent = integer(parent)?;
        if !self.touched.borrow().name(parent, name) {
            return Ok(None);
        }
        let rows = self.query(
            StatementKind::Capture,
            sql::NAME_CHANGE,
            &[&parent, &name, &state.active.0, &state.installed],
            32 + name.len() as u64,
            |row| Ok((optional_serial(row.get(0)?, 0)?, unsigned(row, 1)?)),
        )?;
        let had = rows.last().map(|(_, had)| *had);
        Ok((rows.first().zip(had)).map(|((now, _), had)| (*now, had)))
    }
    /// Whether the removed name has its path taken by what is in the place of
    /// its folder now, or is listed by another removed folder that had the
    /// place too. None when only the base could tell.
    fn taken(
        &self,
        state: &WorkspaceState,
        root: u64,
        (folder, name): (u64, &[u8]),
        seen: &mut Seen,
    ) -> OverlayResult<Option<bool>> {
        let there = match seen.there.entry(folder) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => new.insert(self.in_place_of(state, root, folder)?),
        };
        let Some(there) = there else {
            return Ok(None);
        };
        let mut unknown = false;
        for &folder in there.iter() {
            match self.name_change(state, folder, name)? {
                // Made there, and gone again.
                Some((None, 0)) => {}
                Some(_) => return Ok(Some(true)),
                None => unknown |= self.only_base(state, folder)?,
            }
        }
        Ok((!unknown).then_some(false))
    }
    /// The other folders that have or had the place of `folder`, when that was
    /// removed; none when only the base could tell.
    fn in_place_of(
        &self,
        state: &WorkspaceState,
        root: u64,
        folder: u64,
    ) -> OverlayResult<Option<Vec<u64>>> {
        let removed = |serial| {
            // The root is bound nowhere, and stands.
            let row = self.row_of(state, serial)?.filter(|_| serial != root);
            Ok::<_, OverlayError>(row.is_some_and(|(_, links)| links == 0))
        };
        // The removed folders above the name, up to the first that stands.
        let (mut gone, mut at) = (Vec::new(), folder);
        while removed(at)? {
            let place = self.place_of(state, at)?;
            let Some((parent, name)) = place.filter(|_| gone.len() < DEPTH) else {
                return Ok(None);
            };
            gone.push((at, name));
            at = parent;
        }
        if gone.is_empty() {
            return Ok(Some(Vec::new()));
        }
        // From there down: every other folder that has or had the path.
        let mut there = vec![at];
        for (folder, name) in gone.iter().rev() {
            let mut below = Vec::new();
            for above in there {
                match self.name_change(state, above, name)? {
                    Some((now, had)) => {
                        below.extend(now);
                        if had != 0 && had != *folder && removed(had)? {
                            below.push(had);
                        }
                    }
                    None if self.only_base(state, above)? => return Ok(None),
                    None => {}
                }
            }
            there = below;
        }
        Ok(Some(there))
    }
    /// Whether a name without a changed row in `folder` may be one of the base:
    /// the folder is the base's, and still holds something.
    fn only_base(&self, state: &WorkspaceState, folder: u64) -> OverlayResult<bool> {
        let row = self.inode_at(folder, state.active, state.installed)?;
        Ok(row.is_none_or(|row| {
            row.kind == InodeKind::Directory
                && row.entries != 0
                && row.born <= state.installed as u64
        }))
    }
}
