//! Composed file read: one local layered plan, then one inherited base range
//! and the committed ranges its reference pieces name.
use crate::{BaseView, OverlayFileRead, OverlayRead, SourceView, WorkspaceError, WorkspaceResult};
use layerfs_content::{ContentError, SharedSlice};
use layerfs_overlay::{mask_runs, CapturedReader, FileRead, InodeKind, LocalRead, READ_WINDOW};
use std::io::Write;

impl SourceView {
    /// Reads at most `length` bytes at `offset` into `sink` and returns the
    /// count, short at EOF. One owner job composes the local layers; bytes the
    /// base supplies are then fetched outside the owner as a single range that
    /// covers them, however fragmented, through the bounded base read plan.
    /// The window bounds one request, not the file or the total flow.
    pub fn read(
        &self,
        overlay: &impl OverlayRead,
        serial: u64,
        offset: u64,
        length: u32,
        sink: &mut dyn Write,
    ) -> WorkspaceResult<u64> {
        if length as usize > READ_WINDOW {
            return Err(ContentError::BoundedCapacityExceeded {
                what: "read window",
                limit: READ_WINDOW as u64,
                actual: u64::from(length),
            }
            .into());
        }
        let local = overlay.read(self.source, serial, offset, length)?;
        self.emit_local(
            serial,
            offset,
            length,
            local,
            self.base.identity().0.to_bytes(),
            sink,
        )
    }
    /// Descriptor-read processing custody is independent of descriptor lifetime.
    pub fn read_file(
        &self,
        overlay: &impl OverlayFileRead,
        read: FileRead,
        offset: u64,
        length: u32,
        sink: &mut dyn Write,
    ) -> WorkspaceResult<u64> {
        if read.source().engine() != self.source.engine() {
            return Err(layerfs_overlay::OverlayError::Stale.into());
        }
        let local = overlay.file_read(read, offset, length)?;
        self.read_file_window(read, offset, length, local, sink)
    }
    /// Compose a completed owner window using the same bounded inherited-range
    /// algorithm. The caller retains that completion and the FileRead owner
    /// through all provider/output consumers; this method submits no SQL.
    pub fn read_file_window(
        &self,
        read: FileRead,
        offset: u64,
        length: u32,
        local: Option<LocalRead>,
        sink: &mut dyn Write,
    ) -> WorkspaceResult<u64> {
        if read.source().engine() != self.source.engine() {
            return Err(layerfs_overlay::OverlayError::Stale.into());
        }
        self.emit_local(
            read.serial(),
            offset,
            length,
            local,
            read.source().root(),
            sink,
        )
    }
    /// Sealed input retains its original root even after a known install.
    pub fn read_captured(
        &self,
        overlay: &impl OverlayFileRead,
        reader: CapturedReader,
        serial: u64,
        offset: u64,
        length: u32,
        sink: &mut dyn Write,
    ) -> WorkspaceResult<u64> {
        if reader.capture().engine() != self.source.engine() {
            return Err(layerfs_overlay::OverlayError::Stale.into());
        }
        let local = overlay.captured_read(reader, serial, offset, length)?;
        self.emit_local(serial, offset, length, local, reader.root(), sink)
    }
    fn emit_local(
        &self,
        serial: u64,
        offset: u64,
        length: u32,
        local: Option<LocalRead>,
        root: [u8; 32],
        sink: &mut dyn Write,
    ) -> WorkspaceResult<u64> {
        if length as usize > READ_WINDOW {
            return Err(layerfs_overlay::OverlayError::Invalid("read window").into());
        }
        let root = local
            .as_ref()
            .and_then(|local| local.base_root)
            .unwrap_or(root);
        let base = self.base.at(root)?;
        let Some(local) = local else {
            let plan = base.plan_read(serial, offset, length)?;
            plan.emit(sink)?;
            return Ok(plan.length());
        };
        let data = file_window(Some(base.as_ref()), serial, local)?;
        let data = data.as_slice();
        sink.write_all(data)
            .map_err(|error| WorkspaceError::Service(Box::new(error)))?;
        Ok(data.len() as u64)
    }
}
/// The window with the base bytes of its span `[from, to)`, which start with
/// the span, where the window inherits them. Bytes that are the whole window
/// are the reply as they are, like those of a file nothing changed.
fn inherit(local: &mut LocalRead, from: u64, to: u64, base: SharedSlice) -> Option<SharedSlice> {
    let (first, end) = ((from - local.offset) as usize, (to - local.offset) as usize);
    let (inherited, window) = (base.as_slice(), 0..local.data.len());
    if inherited.len() == window.len()
        && mask_runs(&local.inherited, window.clone()).next() == Some(window)
    {
        return Some(base);
    }
    for run in mask_runs(&local.inherited, first..end) {
        // The base file ends where it ends; beyond that is zero.
        let at = run.start - first;
        let held = inherited.len().saturating_sub(at).min(run.len());
        let (bytes, zeros) = local.data[run].split_at_mut(held);
        bytes.copy_from_slice(&inherited[at..at + held]);
        zeros.fill(0);
    }
    None
}
/// A regular file's local window whose span is `inherited`, for a window
/// without a reference range.
pub(crate) fn inherited_window(
    mut local: LocalRead,
    inherited: SharedSlice,
) -> WorkspaceResult<SharedSlice> {
    let (from, to) = local
        .span
        .filter(|(from, to)| {
            *from >= local.offset && from <= to && to - local.offset <= local.data.len() as u64
        })
        .ok_or(ContentError::InvalidRecord("inherited read span"))?;
    let whole = inherit(&mut local, from, to, inherited);
    Ok(whole.unwrap_or_else(|| local.data.into()))
}
/// A regular file's local window with its inherited bytes read from `base`,
/// which the caller bound to the root those bytes belong to, and the bytes
/// of each reference range read from the committed content the range names,
/// at its source offset, through the same client. A window with no inherited
/// byte and no reference range needs no base.
pub(crate) fn file_window(
    base: Option<&BaseView>,
    serial: u64,
    mut local: LocalRead,
) -> WorkspaceResult<SharedSlice> {
    if local.kind != InodeKind::File {
        return Err(ContentError::WrongLogicalRole.into());
    }
    if let Some((from, to)) = local.span {
        let base = base.ok_or(ContentError::InvalidRecord("inherited window without base"))?;
        let span = u32::try_from(to - from)
            .ok()
            .filter(|span| *span as usize <= READ_WINDOW && from >= local.offset)
            .ok_or(ContentError::InvalidRecord("inherited read span"))?;
        let inherited = base.plan_read(serial, from, span)?.shared()?;
        if let Some(window) = inherit(&mut local, from, to, inherited) {
            return Ok(window);
        }
    }
    if !local.references.is_empty() {
        let base = base.ok_or(ContentError::InvalidRecord(
            "referenced window without base",
        ))?;
        if local.referenced.len() != local.data.len().div_ceil(8) {
            return Err(ContentError::InvalidRecord("reference mask of a window").into());
        }
        let mut held: Option<crate::BaseContent> = None;
        let mut bytes = Vec::new();
        for range in &local.references {
            let first = range
                .offset
                .checked_sub(local.offset)
                .filter(|first| {
                    range.length <= READ_WINDOW as u64
                        && first + range.length <= local.data.len() as u64
                })
                .ok_or(ContentError::InvalidRecord("reference range of a window"))?
                as usize;
            if held
                .as_ref()
                .is_none_or(|content| content.root() != range.source)
            {
                held = Some(base.content(range.source)?);
            }
            let content = held.as_ref().ok_or(ContentError::UnexpectedEof)?;
            bytes.clear();
            // A range beyond the end of its source is an error, never zeros.
            content.read(range.source_offset, range.length, &mut bytes)?;
            // Ranges never overlap: a set bit inside one is a byte it supplies,
            // and a clear one a byte a cell decided.
            for run in mask_runs(&local.referenced, first..first + bytes.len()) {
                let at = run.start - first;
                let length = run.len();
                local.data[run].copy_from_slice(&bytes[at..at + length]);
            }
        }
    }
    Ok(local.data.into())
}
