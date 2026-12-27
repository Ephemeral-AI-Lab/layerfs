//! Releases of forgotten files, collected into one job.
use crate::{
    custody::orphan::Left,
    reclaim::{orphan::file_cells, CELLS, PAGE},
    Overlay, OverlayResult,
};

impl Overlay {
    /// Leaves the release of a small orphan that FORGET let go of for a later
    /// job, together with others. False when the caller has to release it: it
    /// may hold a page of its own, or it has no row to delete at all.
    ///
    /// The releases that wait are bounded by one page: the FORGET that would
    /// fill it runs them first, and so does any step of the queue. Until then
    /// they are what a queued orphan is, and the space they hold is at most
    /// that page.
    pub(crate) fn collect_release(&self, serial: i64) -> OverlayResult<bool> {
        let cells = {
            let open = self.open.borrow();
            match open.orphans.deferred_inode(serial) {
                Some(inode) if open.orphans.left(serial) != Left::Nothing => {
                    file_cells(inode).max(1)
                }
                _ => return Ok(false),
            }
        };
        if cells >= CELLS {
            return Ok(false);
        }
        let waiting = self.open.borrow().forgotten.rows.values().sum::<usize>();
        if waiting + cells >= CELLS {
            self.release_forgotten()?;
        }
        self.open.borrow_mut().forgotten.put(serial, cells);
        Ok(true)
    }
    /// Runs every release that waits, in this job and as one page of work.
    /// The cells of files with consecutive serials, as files made one after
    /// the other have, go with one statement. Returns how many files it
    /// released.
    pub(crate) fn release_forgotten(&self) -> OverlayResult<u64> {
        let serials: Vec<i64> = self.open.borrow().forgotten.rows.keys().copied().collect();
        let active = self.state()?.active.0;
        let mut page = PAGE;
        let mut run: Option<(i64, i64)> = None;
        for serial in serials.iter().copied() {
            self.open.borrow_mut().forgotten.remove(serial);
            // A file held again in the meantime is released by that holder.
            if self.file_refs(serial)? != 0 {
                continue;
            }
            let Some(orphan) = self.orphan(serial)? else {
                continue;
            };
            // The files that wait fill less than a page, but one that was cut
            // may still hold the rows its shrink hid: it takes the page, and
            // the files after it are queued.
            let known = self.known_cells(serial, &orphan)?;
            let Some(cells) = known.filter(|cells| page.take(*cells)) else {
                self.finish_release(serial, orphan, &mut page)?;
                continue;
            };
            match &mut run {
                _ if cells == 0 => {}
                Some((_, to)) if *to + 1 == serial => *to = serial,
                _ => {
                    if let Some(ended) = run.replace((serial, serial)) {
                        self.drop_cells(active, ended)?;
                    }
                }
            }
            self.drop_orphan(serial)?;
        }
        if let Some(run) = run {
            self.drop_cells(active, run)?;
        }
        Ok(serials.len() as u64)
    }
    /// Whether releases wait that no queue item stands for.
    pub fn releases_waiting(&self) -> bool {
        !self.open.borrow().forgotten.rows.is_empty()
    }
}
