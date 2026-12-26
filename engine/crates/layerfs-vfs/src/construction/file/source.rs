//! Fallible indexed edits and exact captured replacement runs over one owner.
use super::{
    context,
    owner::Facts,
    scan::{Scan, Supply},
    state::Shared,
};
use crate::construction::outcome::nanos;
use crate::{BaseContent, BaseView, OverlayCapturedRuns, OverlayOperationRecords};
use layerfs_content::{
    ContentError, ContentResult, Edit, EditSequence, FileRun, FileRuns, FileView, IndexedEditSource,
};
use std::{
    cell::{Cell, RefCell},
    time::Instant,
};

pub(super) struct Input<'s, 'a, P: OverlayCapturedRuns + OverlayOperationRecords + ?Sized> {
    pub provider: &'a P,
    pub shared: &'s Shared<'a, P>,
    pub facts: Facts,
    pub count: usize,
    pub context: &'s [u8],
    scan: RefCell<Scan>,
    position: Cell<u64>,
    restarted: Cell<bool>,
    base: Option<&'s BaseView>,
    /// The file's committed version, when the source gives the complete file.
    whole: Option<&'s FileView>,
    /// The committed content last read for a span that could not be retained.
    committed: RefCell<Option<BaseContent>>,
}
impl<'s, 'a, P: OverlayCapturedRuns + OverlayOperationRecords + ?Sized> Input<'s, 'a, P> {
    pub fn new(
        provider: &'a P,
        shared: &'s Shared<'a, P>,
        facts: Facts,
        count: usize,
        context: &'s [u8],
        base: Option<&'s BaseView>,
        whole: Option<&'s FileView>,
    ) -> ContentResult<Self> {
        Ok(Self {
            provider,
            shared,
            facts,
            count,
            context,
            scan: RefCell::new(Scan::new(
                facts.reader,
                facts.serial,
                facts.final_size,
                facts.base_size,
                whole.is_some(),
            )?),
            position: Cell::new(0),
            restarted: Cell::new(false),
            base,
            whole,
            committed: RefCell::new(None),
        })
    }
    /// Bytes of a reference or of inherited content that the script could
    /// not retain: read from committed content and offered as new bytes.
    /// Correct for any source, and linear in these bytes.
    fn committed(
        &self,
        root: Option<[u8; 32]>,
        offset: u64,
        length: u64,
        output: &mut [u8],
    ) -> ContentResult<FileRun> {
        let count = usize::try_from(length)
            .unwrap_or(usize::MAX)
            .min(output.len());
        let root = root.or(self.facts.file_root.map(|root| root.to_bytes()));
        let (Some(root), Some(base), true) = (root, self.base, count != 0) else {
            return Err(ContentError::InvalidRecord("captured committed source"));
        };
        // The version of a whole file is held already, with all of its bytes.
        let own = self.whole.filter(|file| file.root().to_bytes() == root);
        if let Some(bytes) = own.map(FileView::whole_file_bytes).transpose()?.flatten() {
            let end = offset
                .checked_add(count as u64)
                .ok_or(ContentError::LengthOverflow)?;
            let range = offset as usize..end as usize;
            output[..count].copy_from_slice(bytes.get(range).ok_or(
                ContentError::InvalidRange {
                    start: offset,
                    end,
                    length: bytes.len() as u64,
                },
            )?);
        } else {
            let mut held = self.committed.borrow_mut();
            if held.as_ref().is_none_or(|content| content.root() != root) {
                *held = Some(base.content(root)?);
            }
            let content = held.as_ref().ok_or(ContentError::UnexpectedEof)?;
            content.read(offset, count as u64, &mut &mut output[..count])?;
        }
        let mut owner = self.shared.borrow_mut();
        owner.work.committed_bytes = owner
            .work
            .committed_bytes
            .checked_add(count as u64)
            .ok_or(ContentError::LengthOverflow)?;
        Ok(if output[..count].iter().all(|byte| *byte == 0) {
            FileRun::Zero(count as u64)
        } else {
            FileRun::Data(count)
        })
    }
    fn edit(&self, index: usize) -> ContentResult<Edit> {
        context::edit(self.shared, self.context, self.facts, self.count, index)
    }
    fn run(&self, at: u64, length: u64, output: &mut [u8]) -> ContentResult<FileRun> {
        self.shared.borrow().ready()?;
        if at < self.position.get() {
            if self.restarted.replace(true) {
                return Err(self
                    .shared
                    .borrow_mut()
                    .content(ContentError::InvalidRecord(
                        "captured source extra backwards pass",
                    )));
            }
            *self.scan.borrow_mut() = Scan::new(
                self.facts.reader,
                self.facts.serial,
                self.facts.final_size,
                self.facts.base_size,
                self.whole.is_some(),
            )?;
            let mut owner = self.shared.borrow_mut();
            owner.work.source_resets = owner
                .work
                .source_resets
                .checked_add(1)
                .ok_or(ContentError::LengthOverflow)?;
        }
        let started = Instant::now();
        let result = self
            .scan
            .borrow_mut()
            .read(self.provider, self.shared, at, length, output, false)
            .and_then(|supply| match supply {
                Supply::Run(run) => Ok(run),
                Supply::Committed {
                    root,
                    offset,
                    length,
                } => self.committed(root, offset, length, output),
            });
        {
            let mut owner = self.shared.borrow_mut();
            owner.work.source_ns = owner.work.source_ns.saturating_add(nanos(started));
        }
        let run = result.map_err(|error| self.shared.borrow_mut().content(error))?;
        let length = match run {
            FileRun::Data(count) => count as u64,
            FileRun::Zero(count) => count,
            FileRun::End => {
                return Err(self
                    .shared
                    .borrow_mut()
                    .content(ContentError::UnexpectedEof))
            }
        };
        self.position
            .set(at.checked_add(length).ok_or(ContentError::LengthOverflow)?);
        Ok(run)
    }
}
impl<P: OverlayCapturedRuns + OverlayOperationRecords + ?Sized> EditSequence for Input<'_, '_, P> {
    fn base_len(&self) -> u64 {
        self.facts.base_size
    }
    fn final_len(&self) -> u64 {
        self.facts.final_size
    }
    fn len(&self) -> usize {
        self.count
    }
    fn edit_at(&self, index: usize) -> ContentResult<Edit> {
        self.edit(index)
    }
}
impl<P: OverlayCapturedRuns + OverlayOperationRecords + ?Sized> IndexedEditSource
    for Input<'_, '_, P>
{
    fn replacement_len(&self, index: usize) -> ContentResult<u64> {
        Ok(self.edit(index)?.replacement_len())
    }
    fn read_run_at(&self, index: usize, offset: u64, output: &mut [u8]) -> ContentResult<FileRun> {
        let edit = self.edit(index)?;
        if offset > edit.replacement_len() {
            return Err(self.shared.borrow_mut().content(ContentError::InvalidEdit {
                what: "captured replacement offset",
            }));
        }
        if offset == edit.replacement_len() {
            return Ok(FileRun::End);
        }
        let at = edit
            .start()
            .checked_add(offset)
            .ok_or(ContentError::LengthOverflow)?;
        self.run(at, edit.replacement_len() - offset, output)
    }
}
pub(super) struct Complete<'s, 'a, P: OverlayCapturedRuns + OverlayOperationRecords + ?Sized> {
    pub input: Input<'s, 'a, P>,
    pub position: u64,
    /// Whether the runs follow a sealed context record, checked again before
    /// the stream ends. A base-less file on the direct route has none.
    pub sealed: bool,
    /// Set as a run or the end is handed out, so the consumer's work after it
    /// (chunking, hashing and accepting) is charged to `gap_ns` at the next
    /// call, or by [`Self::finish`] after the last one.
    pub exited: Option<Instant>,
    /// Wall the consumer spent outside this source after each run and the end.
    pub gap_ns: u64,
}
impl<P: OverlayCapturedRuns + OverlayOperationRecords + ?Sized> Complete<'_, '_, P> {
    /// `gap_ns` once the construction returned, with the consumer's work since
    /// its last call: a small file is hashed and accepted, and a chunked one
    /// finishes its last chunk and mapping, only after the end.
    pub fn finish(&mut self) -> u64 {
        if let Some(exited) = self.exited.take() {
            self.gap_ns = self.gap_ns.saturating_add(nanos(exited));
        }
        self.gap_ns
    }
}
impl<P: OverlayCapturedRuns + OverlayOperationRecords + ?Sized> FileRuns for Complete<'_, '_, P> {
    fn read_run(&mut self, output: &mut [u8]) -> ContentResult<FileRun> {
        if let Some(exited) = self.exited.take() {
            self.gap_ns = self.gap_ns.saturating_add(nanos(exited));
        }
        // The caller checked the sealed context before the first run; it is
        // checked again before the stream may end, so no file completes over
        // a context that changed underneath it.
        if self.position == self.input.facts.final_size {
            if self.sealed {
                context::verify(self.input.shared, self.input.context)?;
            }
            self.exited = Some(Instant::now());
            return Ok(FileRun::End);
        }
        let run = self.input.run(
            self.position,
            self.input.facts.final_size - self.position,
            output,
        )?;
        self.position = self
            .position
            .checked_add(match run {
                FileRun::Data(count) => count as u64,
                FileRun::Zero(count) => count,
                FileRun::End => 0,
            })
            .ok_or(ContentError::LengthOverflow)?;
        self.exited = Some(Instant::now());
        Ok(run)
    }
}
