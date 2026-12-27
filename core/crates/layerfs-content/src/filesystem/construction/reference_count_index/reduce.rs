//! Direct fixed reference rows: one record for each inode whose bindings the
//! operation changes, with how many it gained and lost. Which inodes are new
//! and what values they get is asked of the sealed input by the final rows.
use super::window::Window;
use super::wire::{self, Tally};
use crate::filesystem::construction::{
    input::view::OperationInput,
    reference_count::reduce::ReferenceWork,
    serial_state::{rebuilt_root, DroppedParents, SerialState},
};
use crate::object::inode_leaf::InodeValue;
use crate::{ConstructionRecordChange, ContentError, ContentResult};

/// Rows of one job: one record each, inside the 64 keys of one read job and
/// the 64 changes of one guarded job.
pub(super) const PASS_ROWS: usize = 64;
/// Queued rows one release job moves: at most three changes each, inside the
/// 64 changes of one guarded job.
pub(super) const RELEASE_ROWS: usize = 21;

pub(crate) struct IndexedReducer<'s, 'b> {
    pub state: &'s SerialState<'b>,
    pub(super) input: &'s dyn OperationInput,
    pub(super) dropped: &'s dyn DroppedParents,
    pub work: ReferenceWork,
    /// Rows written: every pass must meet exactly this many.
    pub touched: u64,
    /// The highest serial a row was written for, zero before the first.
    pub(super) highest: u64,
    /// Whether any binding was removed: without one nothing is released.
    pub(super) lowered: bool,
    pub(super) window: Window,
}
/// One binding taken from an inode, with its row before and after.
pub(crate) struct Transition {
    serial: u64,
    pub(super) before: Tally,
    pub(super) after: Tally,
    old: Option<Vec<u8>>,
}
impl<'s, 'b> IndexedReducer<'s, 'b> {
    pub fn new(
        state: &'s SerialState<'b>,
        input: &'s dyn OperationInput,
        dropped: &'s dyn DroppedParents,
    ) -> Self {
        Self {
            state,
            input,
            dropped,
            work: ReferenceWork::default(),
            touched: 0,
            highest: 0,
            lowered: false,
            window: Window::default(),
        }
    }
    /// New inodes the result can hold: the declared ones that were not dropped.
    pub fn declared(&self) -> ContentResult<u64> {
        self.input
            .new_rows()
            .checked_sub(self.state.dropped_count())
            .map(|rows| rows as u64)
            .ok_or(ContentError::InvalidRecord("filesystem dropped count"))
    }
    /// Whether the input declares each of at most 64 serials fresh in the
    /// result. It answers for all of them at once; a serial it calls fresh is
    /// then asked of the dropped parents.
    pub(super) fn fresh(&self, serials: &[u64]) -> ContentResult<Vec<bool>> {
        if self.input.new_rows() == 0 {
            return Ok(vec![false; serials.len()]);
        }
        let mut fresh = self.input.are_new(serials)?;
        if fresh.len() != serials.len() {
            return Err(ContentError::InvalidRecord("filesystem fresh answers"));
        }
        for (fresh, serial) in fresh.iter_mut().zip(serials) {
            *fresh = *fresh && !self.dropped.contains(*serial)?;
        }
        Ok(fresh)
    }
    /// A stored row is only read once every held effect is written.
    pub(super) fn settled(&self) -> ContentResult<()> {
        if self.window.is_empty() {
            Ok(())
        } else {
            Err(ContentError::InvalidRecord("filesystem reference window"))
        }
    }
    /// The value a released inode ends with: the supplied one, else its base's,
    /// with the root this operation rebuilt for its directory.
    pub(super) fn last_value(
        &self,
        serial: u64,
        base: InodeValue,
        rebuilt: Option<Vec<u8>>,
    ) -> ContentResult<InodeValue> {
        let mut value = self.input.value_for(serial)?.unwrap_or(base);
        if let Some(root) = rebuilt {
            value.content_root = rebuilt_root(&root)?;
        }
        Ok(value)
    }
    pub fn prepare_removed(&self, serial: u64) -> ContentResult<Transition> {
        if serial == 0 {
            return Err(ContentError::InvalidRecord("inode serial"));
        }
        self.settled()?;
        let old = self.state.read(wire::ROW, serial)?;
        let before = old.as_deref().map(Tally::decode).transpose()?;
        let before = before.unwrap_or_default();
        let after = before.plus(Tally { gained: 0, lost: 1 })?;
        Ok(Transition {
            serial,
            before,
            after,
            old,
        })
    }
    pub fn apply_transition(
        &mut self,
        transition: Transition,
        mut changes: Vec<ConstructionRecordChange>,
    ) -> ContentResult<()> {
        let created = u64::from(transition.old.is_none());
        let touched = self
            .touched
            .checked_add(created)
            .ok_or(ContentError::LengthOverflow)?;
        changes.push(wire::change(
            wire::ROW,
            transition.serial,
            transition.old,
            Some(transition.after.encode()),
        ));
        changes.sort_by_key(|change| change.key);
        self.state.apply(changes)?;
        self.highest = self.highest.max(transition.serial);
        self.touched = touched;
        self.work.rows_touched = self.work.rows_touched.saturating_add(created);
        Ok(())
    }
    pub fn note_retained_binding(&mut self, serial: u64) -> ContentResult<()> {
        self.defer(serial, Tally { gained: 1, lost: 0 })
    }
    pub fn note_removed_binding(&mut self, serial: u64) -> ContentResult<()> {
        self.defer(serial, Tally { gained: 0, lost: 1 })
    }
}
