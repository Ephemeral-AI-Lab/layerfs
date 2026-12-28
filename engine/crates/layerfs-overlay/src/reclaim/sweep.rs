//! One bounded file sweep: orphan release, layer removal and shrink cleanup.
use crate::{
    custody::orphan::{Orphan, DOMAIN},
    db::unsigned,
    layers::Layer,
    reclaim::{Item, Page, CELLS, PAGE, SWEEP},
    sql, Overlay, OverlayError, OverlayResult, StatementKind, CELL_BYTES,
};

const HIDDEN_CELLS: i64 = 0;
const HIDDEN_PIECES: i64 = 1;
const HIDDEN_STEPS: i64 = 2;
const REMOVE_CELLS: i64 = 3;
const REMOVE_INODE: i64 = 6;

const _: () = assert!(CELLS == 14 && PAGE.bytes == 65_536 && PAGE.rows == 64);
const LAYER_PAGE: &str = "SELECT cell_offset,length(data)+ifnull(length(validity),0)
    FROM fs_data WHERE inode=?1 AND generation=?2 ORDER BY cell_offset
    LIMIT ifnull((SELECT min(14,65536/length(data)+1) FROM fs_data
    WHERE inode=?1 AND generation=?2 ORDER BY cell_offset LIMIT 1),0)";
const LAYER_PAGE_DROP: &str = "DELETE FROM fs_data
    WHERE inode=?1 AND generation=?2 AND cell_offset<=?3";
const STEPS_PAGE: &str = "SELECT depth FROM fs_truncate
    WHERE inode=?1 AND generation=?2 AND depth>?3 ORDER BY depth LIMIT 64";
const STEPS_PAGE_DROP: &str = "DELETE FROM fs_truncate
    WHERE inode=?1 AND generation=?2 AND depth>?3 AND depth<=?4";
const HIDDEN_CELL_PAGE: &str = "SELECT cell_offset,epoch,length(data)+ifnull(length(validity),0)
    FROM fs_data WHERE inode=?1 AND generation=?2 AND cell_offset>=?3 AND cell_offset<?5
    ORDER BY cell_offset DESC
    LIMIT ifnull((SELECT CASE WHEN epoch<?4 THEN min(14,65536/length(data)+1) ELSE 64 END
    FROM fs_data WHERE inode=?1 AND generation=?2 AND cell_offset>=?3 AND cell_offset<?5
    ORDER BY cell_offset DESC LIMIT 1),0)";
const HIDDEN_CELL_DROP: &str = "DELETE FROM fs_data
    WHERE inode=?1 AND generation=?2 AND cell_offset>=?3 AND cell_offset<=?4";
const HIDDEN_PIECE_PAGE: &str = "SELECT file_offset,epoch FROM fs_data_ref
    WHERE generation=?1 AND inode=?2 AND file_offset>=?3 AND file_offset<?4
    ORDER BY file_offset DESC LIMIT 64";
const HIDDEN_PIECE_DROP: &str = "DELETE FROM fs_data_ref
    WHERE inode=?1 AND generation=?2 AND file_offset>=?3 AND file_offset<=?4";
const FILES_CELLS_DROP: &str = "DELETE FROM fs_data INDEXED BY fs_data_generation
    WHERE generation=?1 AND inode>=?2 AND inode<=?3";
const RELEASE_LAYERS: &str = "SELECT generation FROM fs_inode
    WHERE inode=?1 AND (generation=-1 OR (generation>?2 AND generation<=?3))
    ORDER BY generation DESC";

#[derive(Clone, Copy)]
struct SweepState {
    phase: i64,
    cursor: i64,
    aux: i64,
    bound: i64,
}

impl SweepState {
    fn remove() -> Self {
        Self {
            phase: REMOVE_CELLS,
            cursor: 0,
            aux: -1,
            bound: 0,
        }
    }
}

#[derive(Clone, Copy)]
enum Progress {
    Done,
    More,
    Parked,
}

/// The payload cells a file of this size has at most.
pub(crate) fn file_cells(inode: &crate::Inode) -> usize {
    inode.size.div_ceil(CELL_BYTES as u64) as usize
}

impl Overlay {
    pub(crate) fn drop_cells(&self, gen: i64, (from, to): (i64, i64)) -> OverlayResult<()> {
        self.execute(
            StatementKind::Reclaim,
            FILES_CELLS_DROP,
            &[&gen, &from, &to],
            24,
        )?;
        Ok(())
    }
    pub(crate) fn drop_pieces(&self, serial: i64, gen: i64, rows: usize) -> OverlayResult<u64> {
        let last = rows.saturating_sub(1) as i64;
        self.execute(
            StatementKind::Reclaim,
            sql::PIECES_DROP,
            &[&gen, &serial, &last],
            32,
        )
    }
    pub(crate) fn drop_piece(&self, (gen, serial): (i64, i64), offset: i64) -> OverlayResult<()> {
        self.execute(
            StatementKind::Reclaim,
            sql::PIECE_DROP,
            &[&gen, &serial, &offset],
            32,
        )?;
        Ok(())
    }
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
    fn save_sweep(
        &self,
        serial: i64,
        target: i64,
        state: &SweepState,
        ready: bool,
    ) -> OverlayResult<()> {
        self.execute(
            StatementKind::Reclaim,
            "INSERT INTO cleanup_task(kind,resource,target,phase,cursor,aux,bound,name,ready)
            VALUES(?1,?2,?3,?4,?5,?6,?7,X'',?8)
            ON CONFLICT(kind,resource,target) DO UPDATE SET phase=excluded.phase,
            cursor=excluded.cursor,aux=excluded.aux,bound=excluded.bound,
            ready=excluded.ready",
            &[
                &SWEEP,
                &serial,
                &target,
                &state.phase,
                &state.cursor,
                &state.aux,
                &state.bound,
                &i64::from(ready),
            ],
            64,
        )?;
        if ready {
            self.maintenance_ready.set(true);
        }
        Ok(())
    }
    pub(crate) fn enqueue_remove_layer(&self, serial: i64, gen: i64) -> OverlayResult<()> {
        let phase = REMOVE_CELLS;
        self.execute(
            StatementKind::Reclaim,
            "INSERT INTO cleanup_task(kind,resource,target,phase,cursor,aux,bound,name,ready)
            VALUES(?1,?2,?3,?4,0,-1,0,X'',1)
            ON CONFLICT(kind,resource,target) DO UPDATE SET phase=?4,cursor=0,aux=-1,
            bound=0,ready=1 WHERE cleanup_task.phase<?4",
            &[&SWEEP, &serial, &gen, &phase],
            48,
        )?;
        self.maintenance_ready.set(true);
        Ok(())
    }
    fn release_layers(&self, serial: i64, orphan: &Orphan) -> OverlayResult<Vec<i64>> {
        self.query(
            StatementKind::Reclaim,
            RELEASE_LAYERS,
            &[&serial, &orphan.floor, &orphan.top],
            24,
            |r| r.get::<_, i64>(0),
        )
    }
    fn queue_release_layer(&self, serial: i64, gen: i64) -> OverlayResult<()> {
        if gen > 0 && self.generation_awaited(gen)? {
            self.save_sweep(serial, gen, &SweepState::remove(), false)
        } else {
            self.enqueue_remove_layer(serial, gen)
        }
    }
    pub(crate) fn enqueue_orphan_release(&self, serial: i64, orphan: &Orphan) -> OverlayResult<()> {
        for gen in self.release_layers(serial, orphan)? {
            self.queue_release_layer(serial, gen)?;
        }
        self.drop_orphan(serial)
    }
    pub(crate) fn schedule_shrink(
        &self,
        serial: i64,
        gen: i64,
        boundary: i64,
        floor: i64,
    ) -> OverlayResult<()> {
        self.execute(
            StatementKind::Reclaim,
            "INSERT INTO cleanup_task(kind,resource,target,phase,cursor,aux,bound,name,ready)
            VALUES(?1,?2,?3,?4,?5,-1,?6,X'',1)
            ON CONFLICT(kind,resource,target) DO UPDATE SET
            phase=?4,cursor=min(cleanup_task.cursor,excluded.cursor),aux=-1,
            bound=min(cleanup_task.bound,excluded.bound),ready=1
            WHERE cleanup_task.phase<?7",
            &[
                &SWEEP,
                &serial,
                &gen,
                &HIDDEN_CELLS,
                &floor,
                &boundary,
                &REMOVE_CELLS,
            ],
            56,
        )?;
        self.maintenance_ready.set(true);
        Ok(())
    }
    pub(crate) fn drop_orphan(&self, serial: i64) -> OverlayResult<()> {
        self.open.borrow_mut().orphans.remove(serial);
        self.orphans_deleted()?;
        let mut state = self.open.borrow_mut();
        if state.references(serial).total() == 0 {
            state.parents.remove(serial as u64);
        }
        Ok(())
    }
    pub(crate) fn known_cells(&self, serial: i64, orphan: &Orphan) -> OverlayResult<Option<usize>> {
        use crate::custody::orphan::Left;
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
    pub(crate) fn finish_release(
        &self,
        serial: i64,
        orphan: Orphan,
        page: &mut Page,
    ) -> OverlayResult<()> {
        let known = self.known_cells(serial, &orphan)?;
        if let Some(cells) = known.filter(|cells| page.take(*cells)) {
            if cells != 0 {
                self.drop_cells(orphan.top, (serial, serial))?;
            }
            return self.drop_orphan(serial);
        }
        let layers = self.release_layers(serial, &orphan)?;
        let mut totals = (0_u64, 0_u64);
        for gen in layers {
            if gen > 0 && self.generation_awaited(gen)? {
                self.save_sweep(serial, gen, &SweepState::remove(), false)?;
                continue;
            }
            if page.rows == 0 {
                self.enqueue_remove_layer(serial, gen)?;
                continue;
            }
            let mut state = SweepState::remove();
            let done = self.sweep_layer_stages(
                serial,
                gen,
                &mut state,
                page,
                &mut totals,
                REMOVE_CELLS,
                REMOVE_INODE,
            )?;
            if !done {
                self.save_sweep(serial, gen, &state, true)?;
            }
        }
        self.drop_orphan(serial)
    }
    fn hidden_cells_step(
        &self,
        serial: i64,
        gen: i64,
        layer: Option<Layer>,
        bound: i64,
        below: i64,
        page: &mut Page,
    ) -> OverlayResult<(u64, u64, i64, bool)> {
        let kind = StatementKind::Reclaim;
        let now = layer.map_or(i64::MAX, |l| l.epoch);
        let below = if below == -1 { i64::MAX } else { below };
        let rows = self.query(
            kind,
            HIDDEN_CELL_PAGE,
            &[&serial, &gen, &bound, &now, &below],
            40,
            |r| Ok((r.get(0)?, r.get(1)?, unsigned(r, 2)?)),
        )?;
        let asked = match rows.first() {
            Some((_, stamp, size)) if *stamp < now => Page::asked(*size),
            _ => PAGE.rows,
        };
        let (mut seen, mut bytes, mut new_below, mut run) = (0_usize, 0_u64, below, None);
        let (mut newest, mut stopped) = (None, false);
        for &(offset, stamp, size) in &rows {
            if page.rows == 0 {
                stopped = true;
                break;
            }
            let hidden = match layer {
                None => true,
                Some(ref held) if stamp == held.epoch || held.height == 0 => false,
                Some(ref held) => {
                    let (boundary, epoch) = match newest {
                        Some(step) => step,
                        None => *newest.insert(self.step(serial, gen, held.height)?),
                    };
                    if offset >= boundary {
                        stamp < epoch
                    } else {
                        self.stale(serial, held, offset, stamp)?
                    }
                }
            };
            if hidden {
                if size != 0 {
                    let (fit, held) = page.fit([size].into_iter());
                    if fit == 0 {
                        stopped = true;
                        break;
                    }
                    page.bytes -= held;
                }
                run = Some((offset, run.map_or(offset, |(_, to)| to)));
                bytes += size;
            } else {
                self.hidden_run(serial, gen, run.take(), HIDDEN_CELL_DROP)?;
                new_below = offset;
            }
            seen += 1;
            page.rows -= 1;
        }
        self.hidden_run(serial, gen, run, HIDDEN_CELL_DROP)?;
        let done = !stopped && seen == rows.len() && seen < asked;
        Ok((seen as u64, bytes, new_below, done))
    }
    fn hidden_pieces_step(
        &self,
        serial: i64,
        gen: i64,
        layer: Option<Layer>,
        bound: i64,
        below: i64,
        page: &mut Page,
    ) -> OverlayResult<(u64, i64, bool)> {
        let kind = StatementKind::Reclaim;
        let below = if below == -1 { i64::MAX } else { below };
        let rows = self.query(
            kind,
            HIDDEN_PIECE_PAGE,
            &[&gen, &serial, &bound, &below],
            40,
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )?;
        let (mut seen, mut new_below, mut run) = (0_usize, below, None);
        let (mut newest, mut stopped) = (None, false);
        for &(offset, stamp) in &rows {
            if page.rows == 0 {
                stopped = true;
                break;
            }
            let hidden = match layer {
                None => true,
                Some(ref held) if stamp == held.epoch || held.height == 0 => false,
                Some(ref held) => {
                    let (boundary, epoch) = match newest {
                        Some(step) => step,
                        None => *newest.insert(self.step(serial, gen, held.height)?),
                    };
                    if offset >= boundary {
                        stamp < epoch
                    } else {
                        self.stale(serial, held, offset, stamp)?
                    }
                }
            };
            if hidden {
                run = Some((offset, run.map_or(offset, |(_, to)| to)));
            } else {
                self.hidden_run(serial, gen, run.take(), HIDDEN_PIECE_DROP)?;
                new_below = offset;
            }
            seen += 1;
            page.rows -= 1;
        }
        self.hidden_run(serial, gen, run, HIDDEN_PIECE_DROP)?;
        let done = !stopped && seen == rows.len() && seen < PAGE.rows;
        Ok((seen as u64, new_below, done))
    }
    fn hidden_run(
        &self,
        serial: i64,
        gen: i64,
        run: Option<(i64, i64)>,
        drop: &str,
    ) -> OverlayResult<()> {
        if let Some((from, to)) = run {
            self.execute(
                StatementKind::Reclaim,
                drop,
                &[&serial, &gen, &from, &to],
                32,
            )?;
        }
        Ok(())
    }
    fn delete_layer_cells_page(
        &self,
        serial: i64,
        gen: i64,
        page: &mut Page,
    ) -> OverlayResult<(u64, u64, bool)> {
        let kind = StatementKind::Reclaim;
        let (mut removed, mut bytes) = (0_u64, 0_u64);
        loop {
            let rows = self.query(kind, LAYER_PAGE, &[&serial, &gen], 16, |r| {
                Ok((r.get::<_, i64>(0)?, unsigned(r, 1)?))
            })?;
            if rows.is_empty() {
                return Ok((removed, bytes, true));
            }
            let first = rows[0].1;
            let (fit, held) = page.fit(rows.iter().map(|row| row.1));
            if fit == 0 {
                return Ok((removed, bytes, false));
            }
            if let Some((last, _)) = rows[..fit].last() {
                self.execute(kind, LAYER_PAGE_DROP, &[&serial, &gen, last], 24)?;
            }
            let stored = rows[..fit].iter().map(|row| row.1).sum::<u64>();
            removed += fit as u64;
            bytes += stored;
            page.rows -= fit;
            page.bytes -= held;
            if fit < rows.len() {
                return Ok((removed, bytes, false));
            }
            if fit < Page::asked(first) || page.spent() {
                return Ok((removed, bytes, fit < Page::asked(first)));
            }
        }
    }
    fn sweep_hidden(
        &self,
        item: &Item,
        state: &mut SweepState,
        page: &mut Page,
        totals: &mut (u64, u64),
    ) -> OverlayResult<Progress> {
        let (serial, gen) = (item.resource, item.target);
        let layer = self.layers(serial, gen, gen - 1)?.pop();
        loop {
            match state.phase {
                HIDDEN_CELLS => {
                    let (rows, bytes, below, done) =
                        self.hidden_cells_step(serial, gen, layer, state.bound, state.aux, page)?;
                    totals.0 += rows;
                    totals.1 += bytes;
                    state.aux = below;
                    if !done {
                        return Ok(Progress::More);
                    }
                    state.phase = HIDDEN_PIECES;
                    state.aux = -1;
                    if page.rows == 0 {
                        return Ok(Progress::More);
                    }
                }
                HIDDEN_PIECES => {
                    let (rows, below, done) =
                        self.hidden_pieces_step(serial, gen, layer, state.bound, state.aux, page)?;
                    totals.0 += rows;
                    state.aux = below;
                    if !done {
                        return Ok(Progress::More);
                    }
                    state.phase = HIDDEN_STEPS;
                    if page.rows == 0 {
                        return Ok(Progress::More);
                    }
                }
                HIDDEN_STEPS => {
                    let most = page.rows.min(PAGE.rows);
                    if most == 0 {
                        return Ok(Progress::More);
                    }
                    let floor = layer.map_or(0, |l| l.height).max(state.cursor);
                    let count = self.drop_layer_steps((serial, gen), floor, most)?;
                    totals.0 += count;
                    page.rows -= count as usize;
                    if count as usize == most {
                        return Ok(Progress::More);
                    }
                    return Ok(Progress::Done);
                }
                _ => return Err(OverlayError::Invalid("sweep phase")),
            }
        }
    }
    fn sweep_layer_stages(
        &self,
        serial: i64,
        gen: i64,
        state: &mut SweepState,
        page: &mut Page,
        totals: &mut (u64, u64),
        cells: i64,
        inode: i64,
    ) -> OverlayResult<bool> {
        loop {
            if state.phase == cells {
                let (rows, bytes, done) = self.delete_layer_cells_page(serial, gen, page)?;
                totals.0 += rows;
                totals.1 += bytes;
                if !done {
                    return Ok(false);
                }
                state.phase = cells + 1;
            } else if state.phase == cells + 1 {
                if !self.pieces_seen.get() {
                    state.phase = cells + 2;
                    continue;
                }
                let most = page.rows.saturating_sub(1);
                if most == 0 {
                    return Ok(false);
                }
                let count = self.drop_pieces(serial, gen, most)?;
                totals.0 += count;
                page.rows -= count as usize;
                if count as usize == most {
                    return Ok(false);
                }
                state.phase = cells + 2;
            } else if state.phase == cells + 2 {
                let most = page.rows.saturating_sub(1);
                if most == 0 {
                    return Ok(false);
                }
                let count = self.drop_layer_steps((serial, gen), 0, most)?;
                totals.0 += count;
                page.rows -= count as usize;
                if count as usize == most {
                    return Ok(false);
                }
                state.phase = inode;
            } else {
                if page.rows == 0 {
                    return Ok(false);
                }
                let removable = if gen == DOMAIN {
                    true
                } else {
                    let state = self.state()?;
                    gen <= state.installed
                        || self
                            .query(
                                StatementKind::Inode,
                                sql::LAYER_SUPERSEDED,
                                &[&serial, &gen, &state.installed, &state.active.0],
                                24,
                                |r| r.get::<_, bool>(0),
                            )?
                            .pop()
                            .ok_or(OverlayError::Stale)?
                };
                if removable {
                    self.drop_inode(StatementKind::Reclaim, serial, gen)?;
                }
                totals.0 += 1;
                page.rows -= 1;
                return Ok(true);
            }
        }
    }
    fn sweep_remove(
        &self,
        item: &Item,
        state: &mut SweepState,
        page: &mut Page,
        totals: &mut (u64, u64),
    ) -> OverlayResult<Progress> {
        let (serial, gen) = (item.resource, item.target);
        if gen > 0 && self.generation_awaited(gen)? {
            return Ok(Progress::Parked);
        }
        let done =
            self.sweep_layer_stages(serial, gen, state, page, totals, REMOVE_CELLS, REMOVE_INODE)?;
        Ok(if done { Progress::Done } else { Progress::More })
    }
    pub(crate) fn maintain_sweep(
        &self,
        item: &Item,
        page: Page,
    ) -> OverlayResult<(u64, u64, bool)> {
        let mut state = SweepState {
            phase: item.phase,
            cursor: item.cursor,
            aux: item.aux,
            bound: item.bound,
        };
        let mut page = page;
        let mut totals = (0_u64, 0_u64);
        let progress = if state.phase <= HIDDEN_STEPS {
            self.sweep_hidden(item, &mut state, &mut page, &mut totals)?
        } else if state.phase >= REMOVE_CELLS && state.phase <= REMOVE_INODE {
            self.sweep_remove(item, &mut state, &mut page, &mut totals)?
        } else {
            return Err(OverlayError::Invalid("sweep phase"));
        };
        match progress {
            Progress::Done => {
                self.finish_item(item)?;
                Ok((totals.0, totals.1, true))
            }
            Progress::More => {
                self.save_sweep(item.resource, item.target, &state, true)?;
                Ok((totals.0, totals.1, false))
            }
            Progress::Parked => {
                self.save_sweep(item.resource, item.target, &state, false)?;
                Ok((totals.0, totals.1, false))
            }
        }
    }
}
