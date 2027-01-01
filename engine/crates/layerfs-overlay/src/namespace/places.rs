//! Where the changed files and folders are, kept with their rows.
//!
//! A Workspace is what its mount shows, so what changed in it is told from
//! here alone: no name is asked of the Store. The base binds an inode in some
//! folder and says nowhere which; but whoever changed the inode reached it by
//! a name, and the kernel was given it. Those names are in memory while the
//! kernel holds the inode (`kernel/names.rs`, `kernel/directory.rs`). The
//! first row of an inode in a generation writes them down, with those of the
//! folders above it, so they outlast the kernel's.
//!
//! From then on the names follow each binding a job publishes, and each name
//! that an installed merge moved, as far as that is told
//! ([`Overlay::rebind_places`]). A folder has
//! one place, and those it was moved from are kept too: a removed one is listed
//! where the base has it (`generation/listed.rs`). An inode made in the active
//! generation needs none: its changed name is its place. A folder made there
//! has one all the same, as names below it are looked for by their folder.
//! All places go with the last changed row (`touched.rs`).
use crate::{
    db::{integer, unsigned},
    sql, Overlay, OverlayResult, StatementKind, WorkspaceState,
};

/// One name of an inode: the folder that holds it, and the name there.
pub(crate) type Place = (u64, Vec<u8>);

/// One name that an installed merge bound to another inode, or to none.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Rebound {
    pub parent: u64,
    pub name: Vec<u8>,
    pub before: Option<u64>,
    pub after: Option<u64>,
}

impl Overlay {
    /// The names the kernel holds of `serial`, and whether it is a folder.
    fn kernel_places(&self, serial: u64) -> (bool, Vec<Place>) {
        let open = self.open.borrow();
        if let Some(row) = open.parents.rows.get(&serial) {
            let place = row.known.then(|| (row.parent, row.name.to_vec()));
            return (true, place.into_iter().collect());
        }
        let names = open.names.rows.get(&serial);
        let names = names.into_iter().flat_map(|names| names.iter());
        (false, names.map(|(at, name)| (at, name.to_vec())).collect())
    }
    /// The places that `statement` reads of `serial`.
    pub(crate) fn kept_places(
        &self,
        statement: &'static str,
        serial: u64,
    ) -> OverlayResult<Vec<Place>> {
        let serial = integer(serial)?;
        self.query(StatementKind::Capture, statement, &[&serial], 8, |row| {
            Ok((unsigned(row, 0)?, row.get(1)?))
        })
    }
    /// Every name known of `serial`; of a folder its one place.
    pub(crate) fn places(&self, serial: u64) -> OverlayResult<Vec<Place>> {
        let (folder, mut places) = self.kernel_places(serial);
        if !folder || places.is_empty() {
            places.extend(self.kept_places(sql::PLACES, serial)?);
        }
        places.sort_unstable();
        places.dedup();
        Ok(places)
    }
    /// Whether a place of `serial` says that it is a folder.
    pub(crate) fn placed_folder(&self, serial: u64) -> OverlayResult<bool> {
        let kept = self.query(
            StatementKind::Capture,
            sql::PLACE_FOLDER,
            &[&integer(serial)?],
            8,
            |row| row.get::<_, bool>(0),
        )?;
        Ok(kept == [true] || self.open.borrow().parents.rows.contains_key(&serial))
    }
    /// Writes one name down; false when it was there, or the folder has one.
    fn put_place(&self, serial: u64, place: &Place, folder: bool) -> OverlayResult<bool> {
        let (parent, name) = place;
        let added = self.execute(
            StatementKind::DirectoryEntry,
            sql::PLACE_PUT,
            &[&integer(serial)?, &integer(*parent)?, name, &folder],
            17 + name.len() as u64,
        )?;
        Ok(added == 1)
    }
    /// Writes down the names the kernel holds of `serial`, and the place of
    /// each folder above it that has none yet.
    pub(crate) fn keep_places(&self, serial: u64) -> OverlayResult<()> {
        let Some(root) = self.open.borrow().mount.map(|(mount, _)| mount.root) else {
            return Ok(());
        };
        if serial == root {
            return Ok(());
        }
        let (folder, places) = self.kernel_places(serial);
        for place in places {
            let mut at = place.0;
            if !self.put_place(serial, &place, folder)? {
                continue;
            }
            while at != root {
                let (true, mut above) = self.kernel_places(at) else {
                    break;
                };
                let Some(place) = above.pop() else { break };
                if !self.put_place(at, &place, true)? {
                    break;
                }
                at = place.0;
            }
        }
        Ok(())
    }
    /// Whether names of `serial` may be written down: it has a changed row, and
    /// was not made in the active generation.
    fn keeps_places(&self, state: &WorkspaceState, serial: u64) -> OverlayResult<bool> {
        let key = integer(serial)?;
        if !self.touched.borrow().inode(key) {
            return Ok(false);
        }
        let row = self.local_row(key, state.active, state.installed)?;
        Ok(row.is_none_or(|row| row.inode.born != state.active.number() as u64))
    }
    /// Takes one file's name away. A folder keeps the place it had.
    fn drop_place(&self, serial: u64, parent: u64, name: &[u8]) -> OverlayResult<()> {
        self.execute(
            StatementKind::DirectoryEntry,
            sql::PLACE_DROP,
            &[&integer(serial)?, &integer(parent)?, &name],
            16 + name.len() as u64,
        )?;
        Ok(())
    }
    /// Writes down a place that a folder no longer has.
    fn had_place(&self, serial: u64, (parent, name): &Place) -> OverlayResult<()> {
        self.execute(
            StatementKind::DirectoryEntry,
            sql::PLACE_HAD,
            &[&integer(serial)?, &integer(*parent)?, name],
            16 + name.len() as u64,
        )?;
        Ok(())
    }
    /// Gives a folder its place. The one it leaves, which one just made has not,
    /// is the kernel's when none was written down.
    fn move_folder(&self, serial: u64, (parent, name): &Place, made: bool) -> OverlayResult<()> {
        let key = integer(serial)?;
        if !made {
            self.keep_places(serial)?;
            self.execute(StatementKind::DirectoryEntry, sql::PLACE_LEFT, &[&key], 8)?;
        }
        self.execute(
            StatementKind::DirectoryEntry,
            sql::PLACE_TAKEN,
            &[&key, &integer(*parent)?, name],
            16 + name.len() as u64,
        )?;
        Ok(())
    }
    /// Follows a published binding of `name` in `parent`, as
    /// [`Self::rebind_kernel_name`] does for the kernel's names. `folder` says
    /// that `target` is one, and `made` that this job made it.
    pub(crate) fn follow_binding(
        &self,
        state: &WorkspaceState,
        (parent, name): (u64, &[u8]),
        (target, folder, made): (Option<u64>, bool, bool),
        holders: &[u64],
    ) -> OverlayResult<()> {
        if self.open.borrow().mount.is_none() {
            return Ok(());
        }
        for &holder in holders {
            // The folder that holds the name is changed too, and has none of it.
            if holder == parent || Some(holder) == target {
                continue;
            }
            if self.keeps_places(state, holder)? {
                // the names it has left, before the kernel forgets them
                self.keep_places(holder)?;
                self.drop_place(holder, parent, name)?;
            }
        }
        let Some(serial) = target else {
            return Ok(());
        };
        let place = (parent, name.to_vec());
        if folder {
            self.move_folder(serial, &place, made)
        } else if self.keeps_places(state, serial)? {
            self.put_place(serial, &place, false).map(drop)
        } else {
            Ok(())
        }
    }
    /// Notes that a merge was installed, whose moves are not followed yet. If
    /// they never are, the next kernel mount starts without a name.
    pub fn installed_merge(&self) {
        self.unfollowed.set(true);
    }
    /// Follows the names that an installed merge moved, in the kernel's record
    /// of them as in the kept one; `last` says that these are the last. A name
    /// that was bound anew since the install stays so.
    ///
    /// Nothing is told of names in a folder that the merge made or removed. So a
    /// folder that lost its place, and was given none yet, is at no known one,
    /// and neither is what was below it.
    pub fn rebind_places(&self, rebound: &[Rebound], last: bool) -> OverlayResult<()> {
        if rebound.is_empty() {
            self.live()?;
            if last {
                self.unfollowed.set(false);
            }
            return Ok(());
        }
        self.atomic(|| {
            let state = self.live()?;
            for entry in rebound {
                let change = self.name_change(&state, entry.parent, &entry.name)?;
                let now = change.map_or(entry.after, |(now, _)| now);
                let place = (entry.parent, entry.name.clone());
                let holders: Vec<u64> = entry.before.into_iter().collect();
                self.rebind_kernel_name(entry.parent, &entry.name, now, &holders);
                if let Some(before) = entry.before.filter(|_| entry.before != now) {
                    if !self.placed_folder(before)? {
                        self.drop_place(before, entry.parent, &entry.name)?;
                    } else {
                        self.lose_folder(before, &place)?;
                    }
                }
                let Some(serial) = entry.after else { continue };
                if !self.placed_folder(serial)? {
                    if now == entry.after && self.touched.borrow().inode(integer(serial)?) {
                        self.put_place(serial, &place, false)?;
                    }
                } else if now != entry.after {
                    // It was here, and was moved on or removed since.
                    self.had_place(serial, &place)?;
                } else {
                    self.move_folder(serial, &place, false)?;
                    let held = self.open.borrow().parents.rows.get(&serial).cloned();
                    if let Some(mut row) = held {
                        (row.parent, row.name) = (place.0, place.1.as_slice().into());
                        row.known = true;
                        self.open.borrow_mut().parents.put(serial, row);
                    }
                }
            }
            Ok(())
        })?;
        if last {
            self.unfollowed.set(false);
        }
        Ok(())
    }
    /// A folder is no longer at `place`. Where it is is known if it was given
    /// another place since, in the kept record or in the kernel's.
    fn lose_folder(&self, serial: u64, place: &Place) -> OverlayResult<()> {
        if self.kept_places(sql::PLACES, serial)?.contains(place) {
            let key = integer(serial)?;
            self.execute(StatementKind::DirectoryEntry, sql::PLACE_LEFT, &[&key], 8)?;
        }
        let mut open = self.open.borrow_mut();
        let held = open.parents.rows.get(&serial).cloned();
        if let Some(mut row) = held.filter(|row| (row.parent, row.name.to_vec()) == *place) {
            row.known = false;
            open.parents.put(serial, row);
        }
        Ok(())
    }
    /// Forgets every name, as a merge that was not followed may have moved it.
    /// Each is known again once it is looked up.
    pub fn forget_places(&self) -> OverlayResult<()> {
        self.atomic(|| {
            self.execute(StatementKind::DirectoryEntry, sql::PLACES_FORGET, &[], 0)?;
            let mut open = self.open.borrow_mut();
            let named: Vec<u64> = open.names.rows.keys().copied().collect();
            named
                .into_iter()
                .for_each(|serial| open.names.forget(serial));
            let held = open.parents.rows.iter();
            let held: Vec<_> = held.map(|(serial, row)| (*serial, row.clone())).collect();
            for (serial, mut row) in held {
                row.known = false;
                open.parents.put(serial, row);
            }
            Ok(())
        })?;
        self.unfollowed.set(false);
        Ok(())
    }
}
