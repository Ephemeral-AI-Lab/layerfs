//! Indexed forward metadata discovery before bounded byte composition.
use super::cursor::CellMetadata;
use crate::{
    db::{integer, unsigned},
    layers::Layer,
    sql, CapturedGap, CapturedRunCursor, CapturedRunReply, CapturedRunStep, CapturedRunWork,
    InodeKind, LocalRead, Overlay, OverlayError, OverlayResult, StatementKind, CELL_BYTES,
    READ_WINDOW, RUN_BYTES,
};
use rusqlite::types::ValueRef;
use std::{collections::VecDeque, ops::ControlFlow};

const CELL: u64 = CELL_BYTES as u64;
const RUN: u64 = RUN_BYTES as u64;
/// Metadata rows after which a job starts no further unit, those of one
/// shapes-only unit and those of one statement; a fixed bound on each.
pub(super) const JOB_ROWS: usize = 64;

/// What the units of one job share.
#[derive(Default)]
pub(crate) struct RunJob {
    /// Rows of each layer read and not yet used.
    rows: [LayerRows; 4],
    /// Payload bytes of the units so far; the job holds one [`READ_WINDOW`].
    payload: usize,
}
#[derive(Default)]
struct LayerRows {
    ahead: VecDeque<(CellMetadata, i64)>,
    /// The layer holds no row after them.
    ended: bool,
}

impl Overlay {
    /// The units of a captured file from `cursor` on, in order: each goes on
    /// where the one before it ends, and the next call where the last one
    /// does. A job ends with the file, after [`JOB_ROWS`] metadata rows, or
    /// when one [`READ_WINDOW`] of payload has no room for another row.
    ///
    /// A unit consumes at most one metadata row per relevant retained layer
    /// (the existing at-most-four layer invariant), plus the newest layer's
    /// following dense rows of a dense run (`local_shape`). Stale rows return
    /// continuation; their original indexed seek positions survive later
    /// windows/gaps.
    pub fn captured_runs(
        &self,
        mut cursor: CapturedRunCursor,
    ) -> OverlayResult<Vec<CapturedRunReply>> {
        self.check_captured_reader(cursor.reader)?;
        let reader = cursor.reader;
        let serial = integer(cursor.serial)?;
        let layers = self.layers(
            serial,
            reader.capture().generation.number(),
            reader.installed,
        )?;
        if let Some(first) = layers.first() {
            if first.kind != InodeKind::File || first.nlink == 0 {
                return Err(OverlayError::Missing);
            }
            if first.size != cursor.size {
                return Err(OverlayError::Invalid("captured run size"));
            }
        }
        let mut generations = [0; 4];
        for (slot, layer) in layers.iter().enumerate() {
            generations[slot] = layer.gen;
        }
        if let Some(count) = cursor.layer_count {
            if count != layers.len() || cursor.generations != generations {
                return Err(OverlayError::Stale);
            }
        } else {
            cursor.layer_count = Some(layers.len());
            cursor.generations = generations;
        }
        let mut job = RunJob::default();
        let mut replies = Vec::new();
        let mut rows = 0;
        loop {
            let reply = self.captured_unit(serial, &layers, cursor, &mut job)?;
            rows += reply.work.metadata_rows;
            if let CapturedRunStep::Window { read, .. } = &reply.step {
                job.payload += read.data.len();
            }
            let next = reply.step.next();
            replies.push(reply);
            match next {
                Some(next) if rows < JOB_ROWS as u64 && job.payload + RUN_BYTES <= READ_WINDOW => {
                    cursor = next;
                }
                _ => return Ok(replies),
            }
        }
    }
    fn captured_unit(
        &self,
        serial: i64,
        layers: &[Layer],
        mut cursor: CapturedRunCursor,
        job: &mut RunJob,
    ) -> OverlayResult<CapturedRunReply> {
        let mut work = CapturedRunWork::default();
        if cursor.at == cursor.size {
            return Ok(reply(CapturedRunStep::End, work));
        }
        if layers.iter().any(|layer| layer.referenced) {
            // A layer holds pieces: the layers decide in order.
            return self.captured_piece_step(serial, layers, cursor, work, job);
        }
        let (needed, mut end, zero) = gap_bounds(layers, cursor.at, cursor.size);
        for (slot, layer) in layers.iter().take(needed).enumerate() {
            self.probe_cell(serial, layer, slot, &mut cursor, &mut work, job)?;
        }
        if cursor.probes[..needed].iter().any(|probe| !probe.ready) {
            return Ok(reply(CapturedRunStep::Continue(cursor), work));
        }
        // A window ends with the widest row that holds its first byte, so a
        // row is composed once, not once for each of its cells.
        let mut window = None;
        for probe in &cursor.probes[..needed] {
            if let Some(cell) = probe.cell {
                if cell.offset <= cursor.at {
                    let cells = cell.length.div_ceil(CELL) * CELL;
                    window = window.max(Some(cell.offset + cells));
                } else {
                    end = end.min(cell.offset);
                }
            }
        }
        let step = if let Some(next) = self.local_shape(serial, layers, cursor, &mut work, job)? {
            self.dense_step(serial, &layers[0], cursor, next)?
        } else if let Some(row_end) = window {
            let to = cursor.size.min(row_end);
            let mut read = self
                .compose_layers(serial, cursor.at, (to - cursor.at) as u32, layers.to_vec())?
                .ok_or(OverlayError::Invalid("captured run layers"))?;
            read.base_root = Some(cursor.reader.capture().base_root);
            CapturedRunStep::Window {
                read: Box::new(read),
                next: cursor.advance(to),
            }
        } else {
            if end <= cursor.at {
                return Err(OverlayError::Invalid("captured run progress"));
            }
            CapturedRunStep::Gap {
                kind: if zero {
                    CapturedGap::Zero
                } else {
                    CapturedGap::Inherited
                },
                offset: cursor.at,
                length: end - cursor.at,
                next: cursor.advance(end),
            }
        };
        Ok(reply(step, work))
    }
}

impl Overlay {
    /// Makes one layer's probe ready for the cursor's byte, or consumes one
    /// stale row on the way: at most one metadata row. A ready probe holds the
    /// first live row of the layer that ends beyond the byte, or none.
    pub(crate) fn probe_cell(
        &self,
        serial: i64,
        layer: &Layer,
        slot: usize,
        cursor: &mut CapturedRunCursor,
        work: &mut CapturedRunWork,
        job: &mut RunJob,
    ) -> OverlayResult<()> {
        let at = cursor.at;
        let probe = &mut cursor.probes[slot];
        if probe.ready || probe.after >= layer.size {
            probe.ready = true;
            return Ok(());
        }
        let floor = at - at % CELL;
        let rows = &mut job.rows[slot];
        match self.next_cell(serial, layer, probe.after, floor, rows)? {
            None => probe.ready = true,
            Some((cell, epoch)) => {
                work.metadata_rows += 1;
                // The next exclusive seek never revisits this physical row.
                probe.after = cell
                    .offset
                    .checked_add(cell.length.div_ceil(CELL) * CELL)
                    .ok_or(OverlayError::Invalid("captured cell boundary"))?;
                if self.stale(serial, layer, integer(cell.offset)?, epoch)? {
                    work.stale_rows += 1;
                } else if cell.offset + cell.length > at {
                    probe.ready = true;
                    probe.cell = Some(cell);
                }
            }
        }
        Ok(())
    }
    /// The first physical row of one layer at or after `after` that ends
    /// beyond `floor`, with its epoch: one the job read before, or the first
    /// of the next ones. One indexed statement reads those, up to
    /// [`JOB_ROWS`] or until they hold a [`READ_WINDOW`].
    fn next_cell(
        &self,
        serial: i64,
        layer: &Layer,
        after: u64,
        floor: u64,
        rows: &mut LayerRows,
    ) -> OverlayResult<Option<(CellMetadata, i64)>> {
        while let Some((cell, epoch)) = rows.ahead.pop_front() {
            if cell.offset >= after && cell.offset + cell.length > floor {
                return Ok(Some((cell, epoch)));
            }
        }
        if rows.ended {
            return Ok(None);
        }
        let mut bytes = 0;
        let mut full = false;
        let read = self.query_until(
            StatementKind::Payload,
            sql::CAPTURED_CELL_METADATA,
            &[
                &serial,
                &layer.gen,
                &integer(after)?,
                &integer(layer.size)?,
                &integer(floor)?,
            ],
            48,
            |row| {
                let offset = unsigned(row, 0)?;
                let epoch: i64 = row.get(1)?;
                let length = unsigned(row, 2)?;
                let mask: Option<u64> = row
                    .get::<_, Option<i64>>(3)?
                    .map(|v| u64::try_from(v).map_err(|_| rusqlite::Error::InvalidQuery))
                    .transpose()?;
                // One cell at most, or a dense row of whole cells.
                if offset % CELL != 0
                    || length == 0
                    || epoch < 0
                    || mask.is_some_and(|bytes| bytes != length.div_ceil(8))
                    || (length > CELL
                        && (mask.is_some() || length % CELL != 0 || offset % RUN + length > RUN))
                {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                let dense = mask.is_none();
                let cell = CellMetadata {
                    offset,
                    length,
                    dense,
                };
                bytes += length;
                full = bytes >= READ_WINDOW as u64;
                Ok(match full {
                    true => ControlFlow::Break((cell, epoch)),
                    false => ControlFlow::Continue((cell, epoch)),
                })
            },
        )?;
        rows.ended = !full && read.len() < JOB_ROWS;
        rows.ahead = read.into();
        Ok(rows.ahead.pop_front())
    }
    /// For a cursor whose first byte lies in a live dense row of the newest
    /// layer: the cursor after that row and the dense live rows that follow
    /// it without a gap. The newest layer decides those bytes whatever lower
    /// layers hold. A shapes-only cursor takes at most `JOB_ROWS` physical
    /// rows and composes no payload; a payload cursor takes rows only while
    /// the interval fits what is left of the job's `READ_WINDOW`, read by
    /// `dense_window`. None leaves the cursor to the ordinary window.
    pub(crate) fn local_shape(
        &self,
        serial: i64,
        layers: &[Layer],
        mut cursor: CapturedRunCursor,
        work: &mut CapturedRunWork,
        job: &mut RunJob,
    ) -> OverlayResult<Option<CapturedRunCursor>> {
        let Some(layer) = layers.first() else {
            return Ok(None);
        };
        let Some(first) = cursor.probes[0]
            .cell
            .filter(|cell| cell.dense && cell.offset <= cursor.at)
        else {
            return Ok(None);
        };
        let reach = if cursor.shapes {
            cursor.size
        } else {
            let room = READ_WINDOW - job.payload;
            cursor.size.min(cursor.at + room as u64)
        };
        let mut to = cursor.size.min(first.offset + first.length);
        let mut rows = 1;
        // A row that stops inside a cell leaves that cell's tail undecided.
        while rows < JOB_ROWS && to < reach && to % CELL == 0 {
            let probe = &mut cursor.probes[0];
            if probe.after >= layer.size {
                break;
            }
            let ahead = &mut job.rows[0];
            let found = self.next_cell(serial, layer, probe.after, to, ahead)?;
            let Some((cell, epoch)) = found else {
                probe.cell = None;
                probe.ready = true;
                break;
            };
            rows += 1;
            work.metadata_rows += 1;
            probe.after = cell
                .offset
                .checked_add(cell.length.div_ceil(CELL) * CELL)
                .ok_or(OverlayError::Invalid("captured cell boundary"))?;
            if self.stale(serial, layer, integer(cell.offset)?, epoch)? {
                work.stale_rows += 1;
                continue;
            }
            probe.cell = Some(cell);
            probe.ready = true;
            let end = cursor.size.min(cell.offset + cell.length);
            if cell.offset != to || !cell.dense || end > reach {
                break;
            }
            to = end;
        }
        Ok(Some(cursor.advance(to)))
    }
    /// The unit for the interval `local_shape` found, from `cursor` to
    /// `next`: its shape alone for a shapes-only cursor, else its bytes.
    pub(crate) fn dense_step(
        &self,
        serial: i64,
        layer: &Layer,
        cursor: CapturedRunCursor,
        next: CapturedRunCursor,
    ) -> OverlayResult<CapturedRunStep> {
        if cursor.shapes {
            return Ok(CapturedRunStep::Local {
                offset: cursor.at,
                length: next.at - cursor.at,
                next,
            });
        }
        let mut read = self.dense_window(serial, layer, cursor.at, next.at)?;
        read.base_root = Some(cursor.reader.capture().base_root);
        Ok(CapturedRunStep::Window {
            read: Box::new(read),
            next,
        })
    }
    /// The bytes of `[at, to)`, which live dense rows of `layer` hold without
    /// a gap, as `local_shape` found them in this job: one statement, each
    /// byte copied once from SQLite, with no decision map and no zeroing.
    fn dense_window(
        &self,
        serial: i64,
        layer: &Layer,
        at: u64,
        to: u64,
    ) -> OverlayResult<LocalRead> {
        let length = to
            .checked_sub(at)
            .filter(|length| *length != 0 && *length <= READ_WINDOW as u64)
            .ok_or(OverlayError::Invalid("captured dense window"))?;
        let mut data = Vec::with_capacity(length as usize);
        self.query(
            StatementKind::Payload,
            sql::CELL_RANGE,
            &[
                &serial,
                &layer.gen,
                &integer(at - at % RUN)?,
                &integer(to)?,
                &integer(at)?,
            ],
            48,
            |row| {
                let offset = unsigned(row, 0)?;
                let (ValueRef::Blob(bytes), ValueRef::Null) = (row.get_ref(2)?, row.get_ref(3)?)
                else {
                    return Err(rusqlite::Error::InvalidQuery);
                };
                // Rows of one layer never share a cell: each row starts where
                // the bytes so far end, the first one at or before `at`.
                let from = at + data.len() as u64;
                let end = offset + bytes.len() as u64;
                if offset > from || end <= from || (from > at && offset != from) {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                let take = &bytes[(from - offset) as usize..(end.min(to) - offset) as usize];
                data.extend_from_slice(take);
                Ok(())
            },
        )?;
        if data.len() as u64 != length {
            return Err(OverlayError::Invalid("captured dense window"));
        }
        let mut observed = self.payload_work.get();
        observed.read_local_copy_bytes = observed.read_local_copy_bytes.saturating_add(length);
        self.payload_work.set(observed);
        Ok(LocalRead {
            kind: InodeKind::File,
            size: layer.size,
            offset: at,
            data,
            inherited: Vec::new(),
            span: None,
            base_root: None,
            references: Vec::new(),
            referenced: Vec::new(),
        })
    }
}

/// The reply of a unit of a file without pieces.
pub(crate) fn reply(step: CapturedRunStep, work: CapturedRunWork) -> CapturedRunReply {
    CapturedRunReply {
        step,
        work,
        referenced: false,
    }
}
/// The layers that can decide byte `at`, the end of the gap that starts
/// there when none does, and whether that gap is zero.
pub(crate) fn gap_bounds(layers: &[Layer], at: u64, size: u64) -> (usize, u64, bool) {
    let mut end = size;
    for (depth, layer) in layers.iter().enumerate() {
        if depth != 0 {
            if at >= layer.size {
                return (depth, end, true);
            }
            end = end.min(layer.size);
        }
        if at >= layer.cutoff {
            return (depth + 1, end, true);
        }
        end = end.min(layer.cutoff);
    }
    (layers.len(), end, false)
}
