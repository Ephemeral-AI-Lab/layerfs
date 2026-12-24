//! Bounded byte writes and the local layered read plan of one window.
use crate::{
    cells::{mark, marked, Stored},
    db::integer,
    layers::Layer,
    payload::{
        bits::{mask_runs, Decided},
        cells::runs::{slot, Shape},
    },
    sql, BaseSource, Capture, InodeKind, LocalRead, Overlay, OverlayError, OverlayResult,
    StatementKind, CELL_BYTES, READ_WINDOW, RUN_BYTES,
};
use rusqlite::{
    blob::{Blob, ZeroBlob},
    ToSql,
};
use std::ops::Range;

const CELL: u64 = CELL_BYTES as u64;
const RUN: u64 = RUN_BYTES as u64;
/// The new rows of a window of at least `PLACED_WINDOW` bytes that are
/// `PLACED_ROW` long are written into their pages after they were stored
/// (`Overlay::put_run`). For one row, opening the blob handle costs what the
/// two copies of a bound row cost: it takes several rows to pay for it.
const PLACED_WINDOW: usize = 2 * RUN_BYTES;
const PLACED_ROW: usize = 4 * CELL_BYTES;

/// What a job knows of the rows its written window can meet in the layer,
/// before it reads any.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Meets {
    /// Rows may lie anywhere.
    Any,
    /// The window starts at or after the length the file had before the job.
    End,
    /// The job inserts the layer's inode row: the layer holds no row.
    Nothing,
}

impl Overlay {
    /// Writes `bytes` at `offset` into one layer inside the caller's
    /// transaction. Whole cells are written one aligned slot of `RUN_BYTES`
    /// at a time: the row shapes of the slots, read once for every write
    /// window of slots ahead, then the bytes replace a live dense row in place
    /// or become one new row bound from the caller's slice. A partly covered
    /// cell is `write_part`: one point read and one write of its row. Prior
    /// fragmentation of the range does not enlarge the work. No row is read
    /// where the layer cannot hold one: in a layer this job inserts, and past
    /// the length the file had before the job in a layer that was never shrunk.
    pub(crate) fn write_cells(
        &self,
        serial: i64,
        layer: &Layer,
        offset: u64,
        bytes: &[u8],
        meets: Meets,
    ) -> OverlayResult<()> {
        let end = offset
            .checked_add(bytes.len() as u64)
            .filter(|end| integer(*end).is_ok())
            .ok_or(OverlayError::Invalid("SQLite signed identity/offset"))?;
        let mut observed = self.payload_work.get();
        observed.write_input_bytes = observed
            .write_input_bytes
            .saturating_add(bytes.len() as u64);
        self.payload_work.set(observed);
        // One handle serves every in-place write of this window. A commit
        // needs it closed, so it never outlives this call.
        let mut blob = None;
        let placed = bytes.len() >= PLACED_WINDOW;
        // Row shapes of the slots ahead, read once for at most one write
        // window of them (a read window for a narrower write), and where that
        // read ends: with a slot or with the last whole cell of this write. A
        // slot known in part would keep the rows that were not read beside
        // its new one. A slot's write changes rows of its own slot only, and a
        // partly covered first cell is written before the first whole one is
        // reached, so the shapes are the rows each slot's own read would
        // return.
        let (mut ahead, mut ahead_to): (Vec<(Shape, bool)>, _) = (Vec::new(), 0);
        let read_ahead = (bytes.len().max(READ_WINDOW) as u64).next_multiple_of(RUN);
        // `height == 0` is a layer no shrink left a row behind in, so it holds
        // none past its length: a window from there on meets no row in a cell
        // it covers from the start.
        let bare = meets == Meets::Nothing;
        let unshaped = bare || (meets == Meets::End && layer.height == 0);
        // The whole-cell runs of such a window, one per slot: each is a new
        // row with no row in its way, so they go to SQLite together as one
        // statement (`put_runs`), before any partly covered cell is read.
        let mut runs = [(0_i64, 0_i64); sql::CELL_PUT_ROWS];
        let mut pending = 0;
        let mut at = offset;
        while at < end {
            let cell = at - at % CELL;
            let whole = at == cell && end - at >= CELL;
            let to = if whole {
                let stop = end.min(cell - cell % RUN + RUN);
                stop - stop % CELL
            } else {
                end.min(cell + CELL)
            };
            let source = &bytes[(at - offset) as usize..(to - offset) as usize];
            let mut observed = self.payload_work.get();
            observed.write_cells = observed
                .write_cells
                .saturating_add((to - cell).div_ceil(CELL));
            observed.partial_write_cells = observed
                .partial_write_cells
                .saturating_add(u64::from(!whole));
            self.payload_work.set(observed);
            let unread = !unshaped && at >= ahead_to;
            if whole && unshaped {
                // A write window touches at most `CELL_PUT_ROWS` slots; a
                // longer caller window is put in several statements.
                if pending == runs.len() {
                    self.put_runs(
                        serial,
                        layer,
                        offset,
                        bytes,
                        &runs[..pending],
                        placed,
                        &mut blob,
                    )?;
                    pending = 0;
                }
                runs[pending] = (at as i64, to as i64);
                pending += 1;
            } else if whole {
                self.put_runs(
                    serial,
                    layer,
                    offset,
                    bytes,
                    &runs[..pending],
                    placed,
                    &mut blob,
                )?;
                pending = 0;
                // One whole cell whose slot is not read yet is a point read, too.
                if unread {
                    let window = at - at % RUN + read_ahead;
                    ahead_to = (end - end % CELL).min(window);
                    let rows = self.shapes(serial, layer.gen, at as i64, ahead_to as i64)?;
                    ahead = self.live_rows(serial, layer, rows)?;
                }
                let ahead = (&ahead[..], placed);
                self.write_whole(serial, layer, at as i64, source, ahead, &mut blob)?;
            } else {
                self.put_runs(
                    serial,
                    layer,
                    offset,
                    bytes,
                    &runs[..pending],
                    placed,
                    &mut blob,
                )?;
                pending = 0;
                let (cell, low) = (cell as i64, (at - cell) as usize);
                let vacant = bare || (unshaped && low == 0);
                let grown =
                    unshaped && !vacant && self.extend_row(serial, layer, (cell, low), source)?;
                if !grown {
                    self.write_part(serial, layer, (cell, low), source, vacant, &mut blob)?;
                }
            }
            at = to;
        }
        self.put_runs(
            serial,
            layer,
            offset,
            bytes,
            &runs[..pending],
            placed,
            &mut blob,
        )?;
        match blob {
            Some(open) => open.close().map_err(|cause| self.failed(cause.into())),
            None => Ok(()),
        }
    }
    /// New dense rows `[from, to)` of `bytes` starting at `offset`, one per
    /// slot and none in the way of another row: one `RUN_INSERT` for one row
    /// and one `cell_zeros` or `cell_puts` statement for several. A row a
    /// shrink left at cell 0 (epoch is not zero) takes the bound form.
    #[allow(clippy::too_many_arguments)]
    fn put_runs<'a>(
        &'a self,
        serial: i64,
        layer: &Layer,
        offset: u64,
        bytes: &[u8],
        runs: &[(i64, i64)],
        placed: bool,
        blob: &mut Option<Blob<'a>>,
    ) -> OverlayResult<()> {
        let part = |(from, to): (i64, i64)| {
            &bytes[(from as u64 - offset) as usize..(to as u64 - offset) as usize]
        };
        let mut runs = runs;
        if runs.is_empty() {
            return Ok(());
        }
        if placed && layer.epoch != 0 && runs[0].0 == 0 {
            self.put_run(serial, layer, (0, None), part(runs[0]), (true, blob))?;
            runs = &runs[1..];
        }
        match runs {
            [] => Ok(()),
            [run] => self.put_run(serial, layer, (run.0, None), part(*run), (placed, blob)),
            _ if placed => {
                let cells: Vec<i64> = runs.iter().map(|run| run.0).collect();
                let lengths: Vec<i64> = runs.iter().map(|run| run.1 - run.0).collect();
                let mut params: Vec<&dyn ToSql> = vec![&serial, &layer.gen, &layer.epoch];
                for (cell, length) in cells.iter().zip(&lengths) {
                    params.push(cell);
                    params.push(length);
                }
                let rows = self.query(
                    StatementKind::Payload,
                    sql::cell_zeros(runs.len()),
                    &params,
                    24 + 16 * runs.len() as u64,
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )?;
                for (cell, row) in rows {
                    let run = runs
                        .iter()
                        .find(|run| run.0 == cell)
                        .ok_or(OverlayError::Invalid("cell row of the written window"))?;
                    self.write_in_place(blob, row, 0, part(*run))?;
                }
                Ok(())
            }
            _ => {
                let parts: Vec<&[u8]> = runs.iter().map(|run| part(*run)).collect();
                let mut params: Vec<&dyn ToSql> = vec![&serial, &layer.gen, &layer.epoch];
                for (run, part) in runs.iter().zip(&parts) {
                    params.push(&run.0);
                    params.push(part);
                }
                let bound = runs
                    .iter()
                    .map(|run| 16 + (run.1 - run.0) as u64)
                    .sum::<u64>();
                self.execute(
                    StatementKind::Payload,
                    sql::cell_puts(runs.len()),
                    &params,
                    24 + bound,
                )?;
                Ok(())
            }
        }
    }
    /// Whole cells `[from, from + source.len())` inside one slot. `ahead`
    /// holds the shapes of the layer's rows from that slot on, as they are
    /// stored now, and whether each is live; `placed` is for `put_run`.
    #[allow(clippy::too_many_arguments)]
    fn write_whole<'a>(
        &'a self,
        serial: i64,
        layer: &Layer,
        from: i64,
        source: &[u8],
        (ahead, placed): (&[(Shape, bool)], bool),
        blob: &mut Option<Blob<'a>>,
    ) -> OverlayResult<()> {
        let to = from + source.len() as i64;
        let part = |low: i64, high: i64| &source[(low - from) as usize..(high - from) as usize];
        let (mut low, mut high) = (from, to);
        // Rows that start inside the range, and the first of them.
        let (mut inside, mut first) = (0, None);
        // The rows that occupy a cell of the range: they start in its slot.
        let start = slot(from);
        let occupying = |(shape, _): &&(Shape, bool)| {
            shape.offset >= start && shape.offset < to && shape.end() > from
        };
        for (shape, live) in ahead.iter().filter(occupying).copied() {
            if shape.offset < from {
                // Only a wide row reaches a later cell. A stale one is
                // garbage in the way; a live one takes its part in place.
                if live {
                    low = shape.end().min(to);
                    self.write_in_place(blob, shape.row, from - shape.offset, part(from, low))?;
                } else {
                    self.drop_row(shape.row)?;
                }
            } else if live && shape.wide() && shape.end() > to {
                high = shape.offset;
                self.write_in_place(blob, shape.row, 0, part(high, to))?;
            } else {
                inside += 1;
                first = first.or(Some((shape, live)));
            }
        }
        if low >= high {
            return Ok(());
        }
        // The row that starts the range takes its bytes, stale or live: the
        // indexes keep its entry. The other rows in it go.
        let (mut rest, mut old) = (low, None);
        if let Some((shape, live)) = first.filter(|(shape, _)| shape.offset == low) {
            if live && inside == 1 && !shape.masked && shape.length == high - low {
                return self.write_in_place(blob, shape.row, 0, part(low, high));
            }
            (inside, rest, old) = (inside - 1, low + CELL as i64, Some(shape.row));
        }
        if inside != 0 {
            self.execute(
                StatementKind::Payload,
                sql::CELLS_DROP,
                &[&serial, &layer.gen, &rest, &high],
                40,
            )?;
        }
        let placed = placed && high - low >= PLACED_ROW as i64;
        self.put_run(serial, layer, (low, old), part(low, high), (placed, blob))
    }
    /// One dense row at cell `at`, whose other cells hold no row: the row
    /// `old` that starts there, or a new one. A `placed` row is stored as
    /// zeros, which SQLite puts into its pages without building them in
    /// memory, and its bytes go there straight from the caller's slice.
    fn put_run<'a>(
        &'a self,
        serial: i64,
        layer: &Layer,
        (at, old): (i64, Option<i64>),
        data: &[u8],
        (placed, blob): (bool, &mut Option<Blob<'a>>),
    ) -> OverlayResult<()> {
        // A layer that lost bytes may keep a row of its first cell
        // (`Overlay::shrink`), which only the upsert replaces.
        let kept = old.is_none() && at == 0 && layer.epoch != 0;
        let zeros = i32::try_from(data.len()).map(ZeroBlob);
        let (value, bound): (&dyn ToSql, _) = match &zeros {
            Ok(zeros) if placed && !kept => (zeros, 0),
            _ => (&data, data.len() as u64),
        };
        let kind = StatementKind::Payload;
        let row = match old {
            Some(row) => {
                self.execute(
                    kind,
                    sql::ROW_RENEW,
                    &[&row, &layer.epoch, value],
                    16 + bound,
                )?;
                row
            }
            None if bound != 0 => return self.put_dense(serial, layer, at, data),
            None => {
                let new: [&dyn ToSql; 5] = [&serial, &layer.gen, &at, &layer.epoch, value];
                self.execute(kind, sql::RUN_INSERT, &new, 40)?;
                self.connection.last_insert_rowid()
            }
        };
        match bound {
            0 => self.write_in_place(blob, row, 0, data),
            _ => Ok(()),
        }
    }
    /// Appends `source` to the last row of the layer when that is a dense row
    /// of one cell that ends at byte `low` of `cell`, where the file ended:
    /// one statement, which finds the row and changes it. False when the
    /// cell holds no such row; then nothing has changed.
    fn extend_row(
        &self,
        serial: i64,
        layer: &Layer,
        (cell, low): (i64, usize),
        source: &[u8],
    ) -> OverlayResult<bool> {
        // Bytes of the cell below the cutoff are inherited: its row is masked.
        if layer.cutoff > cell as u64 {
            return Ok(false);
        }
        let changed = self.execute(
            StatementKind::Payload,
            sql::CELL_EXTEND,
            &[&serial, &layer.gen, &cell, &(low as i64), &source],
            32 + source.len() as u64,
        )?;
        Ok(changed == 1)
    }
    /// The bytes of `source` from `low` on in one partly covered cell. They
    /// go in place where a dense row already holds that range. Bytes that
    /// start the cell or go on from its dense row leave a dense row; only
    /// bytes behind a gap need the validity mask. `vacant` states that the
    /// layer holds no row of the cell, so none is read.
    fn write_part<'a>(
        &'a self,
        serial: i64,
        layer: &Layer,
        (cell, low): (i64, usize),
        source: &[u8],
        vacant: bool,
        blob: &mut Option<Blob<'a>>,
    ) -> OverlayResult<()> {
        let high = low + source.len();
        let mut old = None;
        let found = match vacant {
            true => None,
            false => self.covering(serial, layer.gen, cell, high)?,
        };
        if let Some((shape, stored)) = found {
            let live = !self.stale(serial, layer, shape.offset, shape.epoch)?;
            let within = cell - shape.offset + low as i64;
            let held = !shape.masked && within + source.len() as i64 <= shape.length;
            if live && held {
                return self.write_in_place(blob, shape.row, within, source);
            }
            if live {
                old = stored;
            } else if shape.wide() {
                // The upsert replaces a row of one cell, not a wider one.
                self.drop_row(shape.row)?;
            }
        }
        let (mut data, mut mask) = match old {
            None if low == 0 => return self.put_dense(serial, layer, cell, source),
            Some(old) if low == 0 && high >= old.data.len() => {
                return self.put_dense(serial, layer, cell, source)
            }
            Some(old) if old.validity.is_none() && low <= old.data.len() => {
                // The row ends inside `source`: what it keeps goes before it.
                let mut data = old.data;
                data.truncate(low);
                data.extend_from_slice(source);
                self.copied(high);
                return self.put_dense(serial, layer, cell, &data);
            }
            Some(old) => old.parts()?,
            None => (Vec::new(), Vec::new()),
        };
        // The bytes lie behind or beside a gap, which its mask tells from
        // written zeros. A row ends at a written byte: at its old end or at
        // the last of these.
        if high > data.len() {
            data.resize(high, 0);
            mask.resize(high.div_ceil(8), 0);
        }
        data[low..high].copy_from_slice(source);
        mark(&mut mask, low, high);
        self.copied(source.len());
        let validity = (!marked(&mask, data.len())).then_some(mask);
        let stored = Some((data, validity));
        self.store(serial, layer.gen, cell, layer.epoch, stored)
    }
    /// One dense row at cell `at`, bound from the caller's bytes. A row of
    /// one cell that is there is replaced.
    fn put_dense(&self, serial: i64, layer: &Layer, at: i64, data: &[u8]) -> OverlayResult<()> {
        self.execute(
            StatementKind::Payload,
            sql::CELL_PUT,
            &[
                &serial,
                &layer.gen,
                &at,
                &layer.epoch,
                &data,
                &None::<Vec<u8>>,
            ],
            40 + data.len() as u64,
        )?;
        Ok(())
    }
    /// Counts bytes copied to build one cell.
    fn copied(&self, bytes: usize) {
        let mut observed = self.payload_work.get();
        observed.cell_copy_bytes = observed.cell_copy_bytes.saturating_add(bytes as u64);
        self.payload_work.set(observed);
    }
    /// Local layers of one window over an owned source, composed in this one
    /// owner job. None means no local row: the file is entirely inherited.
    pub fn source_read(
        &self,
        source: BaseSource,
        serial: u64,
        offset: u64,
        length: u32,
    ) -> OverlayResult<Option<LocalRead>> {
        let state = self.source_state(source)?;
        let key = integer(serial)?;
        if let Some(orphan) = self.orphan(key)? {
            return self.orphan_read(key, &orphan, offset, length, true);
        }
        self.read_layers(serial, state.active.0, state.installed, offset, length)
    }
    /// The same composition over the sealed view of a capture, immutable while
    /// the capture is retained.
    pub fn captured_read(
        &self,
        capture: Capture,
        serial: u64,
        offset: u64,
        length: u32,
    ) -> OverlayResult<Option<LocalRead>> {
        self.checked_capture(capture)?;
        let installed = self.state()?.installed;
        self.read_layers(serial, capture.generation.0, installed, offset, length)
    }
    pub(crate) fn read_layers(
        &self,
        serial: u64,
        top: i64,
        installed: i64,
        offset: u64,
        length: u32,
    ) -> OverlayResult<Option<LocalRead>> {
        if length as usize > READ_WINDOW {
            return Err(OverlayError::Invalid("read window"));
        }
        let serial = integer(serial)?;
        let layers = self.layers(serial, top, installed)?;
        if layers
            .first()
            .is_some_and(|layer| layer.kind != InodeKind::Directory && layer.nlink == 0)
        {
            return Err(OverlayError::Missing);
        }
        self.compose_layers(serial, offset, length, layers)
    }
    pub(crate) fn compose_layers(
        &self,
        serial: i64,
        offset: u64,
        length: u32,
        layers: Vec<Layer>,
    ) -> OverlayResult<Option<LocalRead>> {
        if length as usize > READ_WINDOW {
            return Err(OverlayError::Invalid("read window"));
        }
        let Some(first) = layers.first() else {
            return Ok(None);
        };
        // The layer size is a signed SQLite value. Clamp the wire's unsigned
        // offset to it before using the offsets in any payload queries.
        let start = offset.min(first.size);
        let end = offset.saturating_add(u64::from(length)).min(first.size);
        let length = (end - start) as usize;
        let mut read = LocalRead {
            kind: first.kind,
            size: first.size,
            offset: start,
            data: vec![0; length],
            inherited: Vec::new(),
            span: None,
            base_root: None,
            references: Vec::new(),
            referenced: Vec::new(),
        };
        if first.kind == InodeKind::Directory || start == end {
            return Ok(Some(read));
        }
        let mut data = std::mem::take(&mut read.data);
        let mut copied = 0_u64;
        // Bytes `run` of the window, out of the row whose first byte is `cell`.
        let mut copy = |cell: u64, bytes: &[u8], run: Range<usize>| {
            let from = (start + run.start as u64 - cell) as usize;
            let source = &bytes[from..from + run.len()];
            copied += run.len() as u64;
            data[run].copy_from_slice(source);
        };
        let slots = |from: u64, to: u64| {
            (from.clamp(start, end) - start) as usize..(to.clamp(start, end) - start) as usize
        };
        // One layer, no piece of it covering the window, and nothing of the
        // window below its fall-through cutoff: then that layer's rows hold
        // every stored byte of the window and each other byte is a local zero.
        // No two rows of a layer hold the same byte, so nothing has to say
        // which bytes are decided.
        if layers.len() == 1 && !first.referenced && first.cutoff <= start {
            self.each_run(serial, first, (start, end), |cell, bytes, run| {
                copy(cell, bytes, run);
            })?;
            read.data = data;
            self.count_read(copied, length);
            return Ok(Some(read));
        }
        let mut decided = Decided::new(length);
        for (depth, layer) in layers.iter().enumerate() {
            if depth != 0 {
                // A lower view ends at its own EOF; beyond it the byte is zero.
                decided.take(slots(layer.size, end), |_| ());
            }
            if decided.left() == 0 {
                break;
            }
            self.each_run(serial, layer, (start, end), |cell, bytes, run| {
                decided.take(run, |run| copy(cell, bytes, run));
            })?;
            if layer.referenced && decided.left() != 0 {
                // Cells won inside this layer; its pieces decide what is left.
                self.compose_pieces(serial, layer, (start, end), &mut decided, &mut read)?;
            }
            // Nothing at or above the cutoff falls through to the lower view.
            decided.take(slots(layer.cutoff, end), |_| ());
        }
        read.data = data;
        if decided.left() != 0 {
            let (inherited, span) = decided.inherited();
            read.span = Some((start + span.start as u64, start + span.end as u64));
            read.inherited = inherited;
        }
        self.count_read(copied, length + length.div_ceil(8) + read.referenced.len());
        Ok(Some(read))
    }
    fn count_read(&self, copied: u64, zeroed: usize) {
        let mut observed = self.payload_work.get();
        observed.read_local_copy_bytes = observed.read_local_copy_bytes.saturating_add(copied);
        observed.read_window_zeroed_bytes = observed
            .read_window_zeroed_bytes
            .saturating_add(zeroed as u64);
        self.payload_work.set(observed);
    }
    /// The runs of written bytes in the window `[start, end)` that the live
    /// rows of one layer hold, in order: the offset of the row's first byte,
    /// the row's bytes and the bytes of the window the run is.
    fn each_run(
        &self,
        serial: i64,
        layer: &Layer,
        (start, end): (u64, u64),
        mut take: impl FnMut(u64, &[u8], Range<usize>),
    ) -> OverlayResult<()> {
        let mut row = |cell: u64, bytes: &[u8], mask: Option<&[u8]>| {
            let (from, to) = (start.max(cell), end.min(cell + bytes.len() as u64));
            if from >= to {
                return;
            }
            let (slot, first) = ((from - start) as usize, (from - cell) as usize);
            let last = (to - cell) as usize;
            match mask {
                None => take(cell, bytes, slot..slot + last - first),
                Some(mask) => mask_runs(mask, first..last)
                    .map(|run| slot + run.start - first..slot + run.end - first)
                    .for_each(|run| take(cell, bytes, run)),
            }
        };
        let window: [&dyn ToSql; 5] = [
            &serial,
            &layer.gen,
            &((start - start % RUN) as i64),
            &(end as i64),
            &(start as i64),
        ];
        let kind = StatementKind::Payload;
        // A layer without a shrink step (`height` 0) hides no row: every row
        // it holds is live, since only a shrink retires one, and it leaves a
        // step for each row it does not delete. The window then needs no
        // staleness lookup and no `Stored` for each row: the bytes come
        // straight out of the row.
        if layer.height == 0 {
            self.query(kind, sql::CELL_RANGE, &window, 48, |held| {
                row(
                    held.get::<_, i64>(0)? as u64,
                    held.get_ref(2)?.as_blob()?,
                    held.get_ref(3)?.as_blob_or_null()?,
                );
                Ok(())
            })?;
            return Ok(());
        }
        let rows = self.query(kind, sql::CELL_RANGE, &window, 48, |held| {
            Ok((held.get::<_, i64>(0)?, Stored::decode(held, 1)?))
        })?;
        for (cell, stored) in rows {
            if !self.stale(serial, layer, cell, stored.epoch)? {
                row(cell as u64, &stored.data, stored.validity.as_deref());
            }
        }
        Ok(())
    }
}
