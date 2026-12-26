//! Bounded orphan migration and last-owner deletion, independent of Commit count.
use crate::{
    custody::orphan::{Left, Orphan, DOMAIN},
    db::{integer, unsigned},
    reclaim::{Item, Page, CELLS, ORPHAN, PAGE, SERIAL_RETIRE},
    sql, Inode, Overlay, OverlayResult, StatementKind, CELL_BYTES,
};
/// The first payload rows of a layer, one page: `Page::asked` rows.
const LAYER_PAGE: &str = "SELECT cell_offset,length(data)+ifnull(length(validity),0)
    FROM fs_data WHERE inode=?1 AND generation=?2 ORDER BY cell_offset
    LIMIT ifnull((SELECT min(14,65536/length(data)+1) FROM fs_data
    WHERE inode=?1 AND generation=?2 ORDER BY cell_offset LIMIT 1),0)";
const LAYER_PAGE_DROP: &str = "DELETE FROM fs_data
    WHERE inode=?1 AND generation=?2 AND cell_offset<=?3";
/// One page of a layer's shrink rows above depth ?3.
const STEPS_PAGE: &str = "SELECT depth FROM fs_truncate
    WHERE inode=?1 AND generation=?2 AND depth>?3 ORDER BY depth LIMIT 64";
const STEPS_PAGE_DROP: &str = "DELETE FROM fs_truncate
    WHERE inode=?1 AND generation=?2 AND depth>?3 AND depth<=?4";
const _: () = assert!(CELLS == 14 && PAGE.bytes == 65_536);
/// All cells of one generation of the files from serial ?2 to ?3.
const FILES_CELLS_DROP: &str = "DELETE FROM fs_data INDEXED BY fs_data_generation
    WHERE generation=?1 AND inode>=?2 AND inode<=?3";
/// Step calls one releasing job makes: two for the orphan and two for each
/// of its at most two lower layers.
const RELEASE_CALLS: usize = 6;
/// The payload cells a file of this size has at most.
pub(crate) fn file_cells(inode: &Inode) -> usize {
    inode.size.div_ceil(CELL_BYTES as u64) as usize
}
/// What one step leaves of its work.
#[derive(Clone, Copy)]
pub(crate) enum Next {
    /// More is ready now.
    Ready,
    /// More is ready, from this migration cursor: the layer and its last cell.
    From(i64, i64),
    /// Its holder's release wakes it.
    Held,
    Done,
}
/// One step of an orphan or of a layer's retirement without its queue item:
/// the rows and bytes it reports, what it leaves, and the lower layer an
/// orphan's step released, whose retirement the caller queues or runs.
pub(crate) struct Step {
    rows: u64,
    bytes: u64,
    /// What the step took of its page's bytes.
    held: usize,
    next: Next,
    released: Option<i64>,
}
fn step(rows: u64, bytes: u64, next: Next) -> Step {
    Step {
        rows,
        bytes,
        held: 0,
        next,
        released: None,
    }
}
impl Step {
    /// Goes on to the next table once the one before gave all its rows.
    /// `drop` deletes at most as many as it is told, and returns how many:
    /// what is left of the page beside the inode row.
    fn go_on(
        &mut self,
        page: Page,
        drop: impl FnOnce(usize) -> OverlayResult<u64>,
    ) -> OverlayResult<()> {
        if matches!(self.next, Next::Done) {
            let most = page.rows.saturating_sub(self.rows as usize + 1);
            let count = if most == 0 { 0 } else { drop(most)? };
            self.rows += count;
            // As many as were asked for may not be all.
            if count == most as u64 {
                self.next = Next::Ready;
            }
        }
        Ok(())
    }
}
impl Overlay {
    /// The job that dropped an orphan's last reference runs, in its own
    /// transaction, the steps the owner thread would run next for that
    /// serial, in the owner's order: the orphan's step, then the retirement
    /// of each layer this job released, around again. Each call is the step
    /// the queue runs, with its own hold checks, but no queue item is
    /// written for work that ends here. All calls together drop at most one
    /// step's page. What is left is queued as the owner's own step leaves
    /// it: ready, or parked under its hold. `orphan` is the row this job
    /// read after the reference count reached zero, and `page` what the job
    /// may still drop.
    pub(crate) fn finish_release(
        &self,
        serial: i64,
        mut orphan: Orphan,
        page: &mut Page,
    ) -> OverlayResult<()> {
        let known = self.known_cells(serial, &orphan)?;
        if let Some(cells) = known.filter(|cells| page.take(*cells)) {
            if cells != 0 {
                self.drop_cells(orphan.top, (serial, serial))?;
            }
            return self.drop_orphan(serial);
        }
        let ready = self.maintenance_ready.get();
        let item = |kind, target| Item {
            kind,
            resource: serial,
            target,
            phase: 0,
            cursor: 0,
            aux: -1,
            name: Vec::new(),
        };
        let mut calls = 0;
        let spent = |calls, page: &Page| calls == RELEASE_CALLS || page.spent();
        let charge = |page: &mut Page, step: &Step| {
            page.rows = page.rows.saturating_sub(step.rows as usize);
            page.bytes = page.bytes.saturating_sub(step.held);
        };
        // Each call of the orphan's step releases at most one layer.
        let mut own = Next::Ready;
        let mut layers = [(0, Next::Done, false); RELEASE_CALLS];
        let mut released = 0;
        'rounds: loop {
            let mut unfinished = false;
            if matches!(own, Next::Ready) {
                if spent(calls, page) {
                    break;
                }
                calls += 1;
                let step = self.reclaim_orphan(serial, &mut orphan, *page)?;
                charge(page, &step);
                if let Some(gen) = step.released {
                    layers[released] = (gen, Next::Ready, false);
                    released += 1;
                }
                own = step.next;
                unfinished |= !matches!(own, Next::Done);
            }
            // Layers are released newest first and retired oldest first.
            for (gen, next, free) in layers[..released].iter_mut().rev() {
                if matches!(next, Next::Ready) {
                    if spent(calls, page) {
                        break 'rounds;
                    }
                    calls += 1;
                    let step = self.retire_layer(serial, *gen, Some(&orphan), *page, free)?;
                    charge(page, &step);
                    *next = step.next;
                    unfinished |= !matches!(next, Next::Done);
                }
            }
            if !unfinished {
                break;
            }
        }
        // Once its layers are released, an orphan without a row of its own is
        // a record in memory: ending it takes nothing of the page.
        if matches!(own, Next::Ready)
            && orphan.top <= orphan.floor
            && self.open.borrow().orphans.deferred_inode(serial).is_some()
        {
            own = self.reclaim_orphan(serial, &mut orphan, *page)?.next;
        }
        let mut left = false;
        if matches!(own, Next::Done) {
            // An earlier descriptor or reader may have queued the orphan.
            self.finish_item(&item(ORPHAN, DOMAIN))?;
        } else {
            self.mark_orphan_queued(serial);
            self.enqueue(ORPHAN, serial, DOMAIN)?;
            self.wake_orphan(serial)?;
            left = true;
        }
        for (gen, next, _) in &layers[..released] {
            match next {
                Next::Done => {}
                Next::Held => {
                    self.enqueue(SERIAL_RETIRE, serial, *gen)?;
                    self.hold_item(&item(SERIAL_RETIRE, *gen))?;
                }
                _ => {
                    self.queue_retirement(serial, *gen)?;
                    left = true;
                }
            }
        }
        // Nothing of this job is ready: the hint is what it was.
        if !left {
            self.maintenance_ready.set(ready);
        }
        Ok(())
    }
    /// The payload cells the release of a deferred orphan drops, when the
    /// unlinking job told them (`Left`) and no Commit moved the generations
    /// since: they are all it has beside the tombstone, which stays. No
    /// layer, shrink row or queue item is looked for. None when the release
    /// has to look.
    pub(crate) fn known_cells(&self, serial: i64, orphan: &Orphan) -> OverlayResult<Option<usize>> {
        let state = self.state()?;
        if orphan.top != state.active.0 || orphan.floor != state.installed {
            return Ok(None);
        }
        let open = self.open.borrow();
        let cells = open.orphans.deferred_inode(serial).map_or(0, file_cells);
        Ok(match open.orphans.left(serial) {
            Left::Nothing => Some(0),
            Left::Cells => Some(cells.max(1)),
            Left::Unknown => None,
        })
    }
    /// Deletes every cell the files from one serial to another have in
    /// generation `gen`. The caller knows that one page holds them all.
    pub(crate) fn drop_cells(&self, gen: i64, (from, to): (i64, i64)) -> OverlayResult<()> {
        let kind = StatementKind::Reclaim;
        self.execute(kind, FILES_CELLS_DROP, &[&gen, &from, &to], 24)?;
        Ok(())
    }
    /// Ends the custody of an orphan whose rows are gone.
    pub(crate) fn drop_orphan(&self, serial: i64) -> OverlayResult<()> {
        self.open.borrow_mut().orphans.remove(serial);
        self.orphans_deleted()?;
        self.drop_custody(serial)
    }
    /// The queue item's part of a step: the released layer's retirement
    /// queued, the item advanced, parked or finished.
    fn settle_item(&self, item: &Item, step: Step) -> OverlayResult<(u64, u64, bool)> {
        if let Some(gen) = step.released {
            self.queue_retirement(item.resource, gen)?;
        }
        match step.next {
            Next::Ready => {}
            Next::From(phase, aux) => self.advance_item(item, phase, 0, aux, &[])?,
            Next::Held => self.hold_item(item)?,
            Next::Done => self.finish_item(item)?,
        }
        Ok((step.rows, step.bytes, matches!(step.next, Next::Done)))
    }
    /// A generation cursor that already skipped this independent source
    /// does not restart: the layer an orphan released is retired by its own
    /// ready item.
    fn queue_retirement(&self, serial: i64, gen: i64) -> OverlayResult<()> {
        self.execute(
            StatementKind::Reclaim,
            "INSERT INTO cleanup_task(kind,resource,target) VALUES(?1,?2,?3)
            ON CONFLICT(kind,resource,target) DO UPDATE SET ready=1",
            &[&SERIAL_RETIRE, &serial, &gen],
            32,
        )?;
        self.maintenance_ready.set(true);
        Ok(())
    }
    /// The parent record of a file nothing references.
    pub(crate) fn drop_custody(&self, serial: i64) -> OverlayResult<()> {
        let mut state = self.open.borrow_mut();
        if state.references(serial).total() == 0 {
            let state = &mut *state;
            state
                .shared
                .parent_remove(&mut state.shared_undo, serial as u64);
        }
        Ok(())
    }
    pub(crate) fn maintain_orphan(
        &self,
        item: &Item,
        page: Page,
    ) -> OverlayResult<(u64, u64, bool)> {
        let serial = item.resource;
        let Some(mut orphan) = self.orphan(serial)? else {
            self.drop_custody(serial)?;
            self.finish_item(item)?;
            return Ok((0, 0, true));
        };
        let step = if self.file_refs(serial)? != 0 {
            self.migrate_orphan(serial, orphan, (item.phase, item.aux))?
        } else {
            self.reclaim_orphan(serial, &mut orphan, page)?
        };
        self.settle_item(item, step)
    }
    /// One step of an orphan that a descriptor, a reader or a lookup holds:
    /// one cell of its newest lower layer moves into its own domain, or that
    /// layer is released. `cursor` is the layer and the last cell moved.
    fn migrate_orphan(
        &self,
        serial: i64,
        orphan: Orphan,
        cursor: (i64, i64),
    ) -> OverlayResult<Step> {
        self.materialize_orphan(serial)?;
        if orphan.top > orphan.floor {
            let lower = self
                .layers(serial, orphan.top, orphan.floor)?
                .first()
                .copied();
            if let Some(lower) = lower {
                if self.generation_awaited(lower.gen)? {
                    let mut state = self.open.borrow_mut();
                    state.waits.put((lower.gen, serial), ());
                    return Ok(step(0, 0, Next::Held));
                }
                let upper = self.orphan_layer(serial)?;
                let cell=self.query(StatementKind::Reclaim,"SELECT cell_offset FROM fs_data
                    WHERE inode=?1 AND generation=?2 AND cell_offset>?3 ORDER BY cell_offset LIMIT 1",
                    &[&serial,&lower.gen,&if cursor.0==lower.gen {cursor.1}else{-1}],32,|r|r.get::<_,i64>(0))?.pop();
                if let Some(cell) = cell {
                    // Snapshot owners are fenced above: the row moves into
                    // the orphan's domain, keeping its physical custody.
                    let bytes = self.transfer_row(serial, &lower, &upper, cell)?;
                    return Ok(step(1, bytes, Next::From(lower.gen, cell)));
                }
                // Its cells have moved: its pieces follow, one step each.
                if lower.referenced && self.transfer_piece(serial, &lower, &upper)? {
                    return Ok(step(1, 0, Next::Ready));
                }
                self.execute(StatementKind::Inode,"UPDATE fs_inode SET inherited_cutoff=min(inherited_cutoff,?2) WHERE inode=?1 AND generation=-1",
                    &[&serial,&integer(lower.cutoff)?],24)?;
                self.release_orphan_layer(serial, lower.gen, (lower.gen - 1).max(orphan.floor))?;
                return Ok(Step {
                    released: Some(lower.gen),
                    ..step(1, 0, Next::From(0, -1))
                });
            }
            let mut state = self.open.borrow_mut();
            state.orphans.owners.put(
                serial,
                Orphan {
                    top: orphan.floor,
                    ..orphan
                },
            );
        }
        Ok(step(0, 0, Next::Held))
    }
    /// One step of an orphan nothing holds: its newest lower layer is
    /// released, or a page of its own rows is dropped, and its inode row with
    /// the last of them. `orphan` follows the row.
    fn reclaim_orphan(&self, serial: i64, orphan: &mut Orphan, page: Page) -> OverlayResult<Step> {
        // On last owner release, lower namespace ownership is separate. Target
        // only already-retired source rows; future installs own remaining ones.
        if orphan.top > orphan.floor {
            let lower = self
                .layers(serial, orphan.top, orphan.floor)?
                .first()
                .copied();
            if let Some(lower) = lower {
                let next = (lower.gen - 1).max(orphan.floor);
                self.release_orphan_layer(serial, lower.gen, next)?;
                orphan.top = next;
                return Ok(Step {
                    released: Some(lower.gen),
                    ..step(0, 0, Next::Ready)
                });
            }
        }
        if self.open.borrow().orphans.deferred_inode(serial).is_some() {
            self.drop_orphan(serial)?;
            return Ok(step(0, 0, Next::Done));
        }
        let mut step = self.drop_layer_rows(serial, DOMAIN, page)?;
        if !matches!(step.next, Next::Done) {
            return Ok(step);
        }
        self.drop_inode(StatementKind::Reclaim, serial, DOMAIN)?;
        self.drop_orphan(serial)?;
        step.rows += 1;
        Ok(step)
    }
    pub(crate) fn retire_serial(&self, item: &Item, page: Page) -> OverlayResult<(u64, u64, bool)> {
        let step = self.retire_layer(item.resource, item.target, None, page, &mut false)?;
        self.settle_item(item, step)
    }
    /// One step of retiring layer `gen` of a serial: held by an unsettled
    /// capture, a captured reader or the serial's orphan, or a page of its
    /// rows dropped, and its superseded inode row with the last of them.
    /// `orphan` is the serial's orphan row when the caller holds it as this
    /// job left it. `free` tells that an earlier step of the same job found
    /// that no capture or generation owner awaits the layer: the job writes
    /// none.
    fn retire_layer(
        &self,
        serial: i64,
        gen: i64,
        orphan: Option<&Orphan>,
        page: Page,
        free: &mut bool,
    ) -> OverlayResult<Step> {
        if (!*free && self.generation_awaited(gen)?)
            || match orphan {
                Some(orphan) => orphan.holds(gen),
                None => self.orphan_holds(serial, gen)?,
            }
        {
            return Ok(step(0, 0, Next::Held));
        }
        *free = true;
        let mut step = self.drop_layer_rows(serial, gen, page)?;
        if !matches!(step.next, Next::Done) {
            return Ok(step);
        }
        // Active tombstones prevent serial lookup falling through to the old
        // base. Only already-installed metadata may be physically removed:
        // a row at or below the install frontier, or one a later row of the
        // view supersedes. The fixed runtime frontier and this serial's
        // indexed later rows decide the same predicate.
        let state = self.state()?;
        let removable = gen <= state.installed
            || self
                .query(
                    StatementKind::Inode,
                    sql::LAYER_SUPERSEDED,
                    &[&serial, &gen, &state.installed, &state.active.0],
                    24,
                    |r| r.get::<_, bool>(0),
                )?
                .pop()
                .ok_or(crate::OverlayError::Stale)?;
        if removable {
            self.drop_inode(StatementKind::Reclaim, serial, gen)?;
        }
        step.rows += 1;
        Ok(step)
    }
    /// Drops what a layer holds beside its inode row, as far as `page` goes:
    /// payload, then pieces, then shrink rows. Done when none is left and the
    /// page has room for the inode row.
    fn drop_layer_rows(&self, serial: i64, gen: i64, page: Page) -> OverlayResult<Step> {
        let mut step = self.drop_layer_page(serial, gen, page)?;
        if self.pieces_seen.get() {
            step.go_on(page, |most| self.drop_pieces(serial, gen, most))?;
        }
        step.go_on(page, |most| self.drop_layer_steps((serial, gen), 0, most))?;
        Ok(step)
    }
    /// Drops the first payload rows of a layer that fit `page`: the widths of
    /// those `Page::asked` for are read, and one statement deletes them. When
    /// they leave room it asks again. Done when the layer holds no more.
    fn drop_layer_page(&self, serial: i64, gen: i64, page: Page) -> OverlayResult<Step> {
        let kind = StatementKind::Reclaim;
        let mut left = page;
        let mut step = step(0, 0, Next::Ready);
        loop {
            let rows = self.query(kind, LAYER_PAGE, &[&serial, &gen], 16, |r| {
                Ok((r.get::<_, i64>(0)?, unsigned(r, 1)?))
            })?;
            let first = rows.first().map_or(0, |row| row.1);
            let (fit, held) = left.fit(rows.iter().map(|row| row.1));
            if let Some((last, _)) = rows[..fit].last() {
                self.execute(kind, LAYER_PAGE_DROP, &[&serial, &gen, last], 24)?;
            }
            step.rows += fit as u64;
            step.bytes += rows[..fit].iter().map(|row| row.1).sum::<u64>();
            left.rows -= fit;
            left.bytes -= held;
            if fit < rows.len() {
                // The next row waits for a fresh page: this one is spent.
                step.held = page.bytes;
                return Ok(step);
            }
            step.held = page.bytes - left.bytes;
            if fit < Page::asked(first) {
                step.next = Next::Done;
                return Ok(step);
            }
            if left.spent() {
                return Ok(step);
            }
        }
    }
    /// Drops the lowest shrink rows of a layer above depth `floor`, at most
    /// `most` of them, and returns how many.
    pub(crate) fn drop_layer_steps(
        &self,
        (serial, gen): (i64, i64),
        floor: i64,
        most: usize,
    ) -> OverlayResult<u64> {
        let kind = StatementKind::Reclaim;
        let above: [&dyn rusqlite::ToSql; 3] = [&serial, &gen, &floor];
        let rows = self.query_rows((kind, STEPS_PAGE), &above, 24, most, |r| r.get(0))?;
        match rows.last() {
            Some(last) => {
                let last: &i64 = last;
                self.execute(kind, STEPS_PAGE_DROP, &[&serial, &gen, &floor, last], 32)
            }
            None => Ok(0),
        }
    }
    pub(crate) fn wake_orphan(&self, serial: i64) -> OverlayResult<()> {
        let changed = self.execute(
            StatementKind::Reclaim,
            "UPDATE cleanup_task SET ready=1 WHERE kind=?1 AND resource=?2 AND target=-1",
            &[&ORPHAN, &serial],
            24,
        )?;
        if changed != 0 {
            self.maintenance_ready.set(true)
        }
        Ok(())
    }
}
