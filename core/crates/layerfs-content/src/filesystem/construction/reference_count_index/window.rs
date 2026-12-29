//! The reducer's write-behind window: the binding effects of a fixed number of
//! inodes, written in serial order.
use super::reduce::{IndexedReducer, PASS_ROWS};
use super::wire::{self, Tally};
use crate::{ContentError, ContentResult};
use std::collections::BTreeMap;

/// Inodes the window holds, about 40 KiB. The names of a directory are in
/// name order and their serials are not: the wider the window, the closer
/// together lie the rows of one job.
const WINDOW_ROWS: usize = 1024;

/// Held effects by serial. The map never grows with the operation.
#[derive(Default)]
pub(super) struct Window(BTreeMap<u64, Tally>);
impl Window {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
impl IndexedReducer<'_, '_> {
    /// Holds one binding effect for the window's write. The window is written
    /// first when it is full.
    pub(super) fn defer(&mut self, serial: u64, effect: Tally) -> ContentResult<()> {
        if serial == 0 {
            return Err(ContentError::InvalidRecord("inode serial"));
        }
        if self.window.0.len() == WINDOW_ROWS && !self.window.0.contains_key(&serial) {
            self.flush()?;
        }
        let held = self.window.0.entry(serial).or_default();
        *held = held.plus(effect)?;
        self.lowered |= effect.lost != 0;
        Ok(())
    }
    /// Writes every held effect, [`PASS_ROWS`] inodes to a job.
    pub(crate) fn flush(&mut self) -> ContentResult<()> {
        let mut effects = std::mem::take(&mut self.window.0).into_iter();
        loop {
            let rows = effects.by_ref().take(PASS_ROWS).collect::<Vec<_>>();
            if rows.is_empty() {
                return Ok(());
            }
            self.write(rows)?;
        }
    }
    /// Reads the rows of at most [`PASS_ROWS`] inodes in one job, adds the
    /// effects to them and writes them in one job, each guarded by what was
    /// read. A refusal writes nothing of the job.
    fn write(&mut self, effects: Vec<(u64, Tally)>) -> ContentResult<()> {
        // No row lies past the highest serial one was written for: a serial
        // above it is not read, and its write is guarded by the row's absence.
        let read = effects.partition_point(|(serial, _)| *serial <= self.highest);
        let mut stored = Vec::new();
        if read > 0 {
            let keys = effects[..read]
                .iter()
                .map(|(serial, _)| wire::key(wire::ROW, *serial))
                .collect::<Vec<_>>();
            stored = self.state.read_keys(&keys)?;
        }
        stored.resize(effects.len(), None);
        let mut created = 0_u64;
        let mut changes = Vec::with_capacity(effects.len());
        for ((serial, effect), old) in effects.into_iter().zip(stored) {
            let before = old.as_deref().map(Tally::decode).transpose()?;
            let after = before.unwrap_or_default().plus(effect)?;
            created += u64::from(before.is_none());
            changes.push(wire::change(wire::ROW, serial, old, Some(after.encode())));
            self.highest = self.highest.max(serial);
        }
        let touched = self
            .touched
            .checked_add(created)
            .ok_or(ContentError::LengthOverflow)?;
        self.state.apply(changes)?;
        self.touched = touched;
        self.work.rows_touched = self.work.rows_touched.saturating_add(created);
        Ok(())
    }
}
