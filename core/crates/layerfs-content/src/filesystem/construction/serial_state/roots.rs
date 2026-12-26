//! Rebuilt roots: a resident map, or records written by the window and read
//! back in one sealed pass.
use super::{codec, RecordPass, SerialState};
use crate::{ContentError, ContentResult, ObjectId};
use std::collections::BTreeMap;

/// Roots written in one job.
const ROOT_WINDOW: usize = 64;

pub(crate) struct RebuiltRoots<'s, 'b> {
    state: &'s SerialState<'b>,
    /// Without records every root. With them those not written yet.
    memory: BTreeMap<u64, ObjectId>,
    /// Roots written to the records.
    written: u64,
}
impl<'s, 'b> RebuiltRoots<'s, 'b> {
    pub fn new(state: &'s SerialState<'b>) -> Self {
        Self {
            state,
            memory: BTreeMap::new(),
            written: 0,
        }
    }
    pub fn insert(&mut self, serial: u64, root: ObjectId) -> ContentResult<()> {
        self.memory.insert(serial, root);
        if self.memory.len() >= ROOT_WINDOW {
            self.settle()?;
        }
        Ok(())
    }
    /// Writes the roots that are still held: what reads the records comes after.
    pub fn settle(&mut self) -> ContentResult<()> {
        if !self.state.backed() || self.memory.is_empty() {
            return Ok(());
        }
        let roots = std::mem::take(&mut self.memory);
        let written = self
            .written
            .checked_add(roots.len() as u64)
            .ok_or(ContentError::LengthOverflow)?;
        self.state.put_roots(roots)?;
        self.written = written;
        Ok(())
    }
    pub fn get(&self, serial: u64) -> ContentResult<Option<ObjectId>> {
        match self.memory.get(&serial) {
            None if self.state.backed() => self.state.root(serial),
            held => Ok(held.copied()),
        }
    }
    /// The resident roots in serial order.
    pub fn resident(&self) -> impl Iterator<Item = (u64, ObjectId)> + '_ {
        self.memory.iter().map(|(serial, root)| (*serial, *root))
    }
    /// The written roots in serial order. One that was lost since is refused
    /// where the pass ends: it cannot leave a directory with its old names.
    pub fn pass(&self) -> Box<dyn Iterator<Item = ContentResult<(u64, ObjectId)>> + '_> {
        let mut pass =
            RecordPass::new(codec::ROOT, self.written, "filesystem rebuilt root missing");
        let mut page = Vec::new().into_iter();
        Box::new(std::iter::from_fn(move || {
            if !self.memory.is_empty() {
                let refusal = ContentError::InvalidRecord("filesystem rebuilt root window");
                return Some(Err(refusal));
            }
            if page.len() == 0 {
                match pass.next(self.state, 64) {
                    Ok(records) => page = records.into_iter(),
                    Err(refusal) => return Some(Err(refusal)),
                }
            }
            page.next()
                .map(|(serial, root): (u64, Vec<u8>)| Ok((serial, codec::root(&root)?)))
        }))
    }
}
