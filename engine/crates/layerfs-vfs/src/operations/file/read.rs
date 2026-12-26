//! Composed file read: one local layered plan, then one inherited base range
//! and the committed ranges its reference pieces name.
use crate::{BaseView, OverlayFileRead, OverlayRead, SourceView, WorkspaceError, WorkspaceResult};
use layerfs_content::{ContentError, SharedSlice};
use layerfs_overlay::{mask_runs, CapturedReader, FileRead, InodeKind, LocalRead, READ_WINDOW};
use std::io::Write;

/// One stretch of a file whose bytes are committed bytes of one content
/// root: `[offset, offset + length)` of the file are the bytes of that root
/// from `source_offset`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BaseRun {
    pub offset: u64,
    pub length: u64,
    pub source_offset: u64,
}
/// Most stretches of committed bytes one read window answers. A window whose
/// bytes alternate more is answered up to this many; the rest are new bytes.
const BASE_RUNS: usize = 16;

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
    /// [`Self::read`] that also answers which stretches of the window are
    /// committed bytes of content root `root`: inherited bytes at their own
    /// offset, and bytes a reference piece names from that root. Every other
    /// byte is new. With no root, only inherited bytes are stretches.
    pub fn read_base(
        &self,
        overlay: &impl OverlayRead,
        serial: u64,
        offset: u64,
        length: u32,
        root: Option<[u8; 32]>,
        sink: &mut dyn Write,
    ) -> WorkspaceResult<(u64, Vec<BaseRun>)> {
        if length as usize > READ_WINDOW {
            return Err(ContentError::BoundedCapacityExceeded {
                what: "read window",
                limit: READ_WINDOW as u64,
                actual: u64::from(length),
            }
            .into());
        }
        let local = overlay.read(self.source, serial, offset, length)?;
        let inherited = local.is_none();
        let mut runs = local
            .as_ref()
            .map_or_else(Vec::new, |local| base_runs(local, root));
        let count = self.emit_local(
            serial,
            offset,
            length,
            local,
            self.base.identity().0.to_bytes(),
            sink,
        )?;
        if inherited && count != 0 {
            runs.push(BaseRun {
                offset,
                length: count,
                source_offset: offset,
            });
        }
        Ok((count, runs))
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
/// The stretches of one local window whose bytes are committed bytes of
/// `root`, in file order. An inherited byte is the base file's byte at its own
/// offset; a byte of a reference range whose source is `root` is that root's
/// byte at the range's source offset. A uniform mask byte decides its eight
/// slots at once.
fn base_runs(local: &LocalRead, root: Option<[u8; 32]>) -> Vec<BaseRun> {
    let end = local.offset + local.data.len() as u64;
    let mut runs = Runs::default();
    for index in 0..local.data.len().div_ceil(8) {
        let from = local.offset + index as u64 * 8;
        let to = (from + 8).min(end);
        let inherited = local.inherited.get(index).copied().unwrap_or(0);
        let referenced = local.referenced.get(index).copied().unwrap_or(0);
        if inherited == u8::MAX {
            runs.feed(from, to, from);
            continue;
        }
        if inherited == 0 && referenced == 0 {
            runs.close();
            continue;
        }
        for (bit, at) in (from..to).enumerate() {
            let source = if inherited & (1 << bit) != 0 {
                Some(at)
            } else if referenced & (1 << bit) != 0 {
                local
                    .references
                    .iter()
                    .find(|range| range.offset <= at && at - range.offset < range.length)
                    .filter(|range| Some(range.source) == root)
                    .map(|range| range.source_offset + (at - range.offset))
            } else {
                None
            };
            match source {
                Some(source) => runs.feed(at, at + 1, source),
                None => runs.close(),
            }
        }
    }
    runs.close();
    runs.runs
}
/// Stretches of committed bytes found so far, with the one still growing.
#[derive(Default)]
struct Runs {
    runs: Vec<BaseRun>,
    /// First byte, next byte and next source byte of the stretch being read.
    open: Option<(u64, u64, u64)>,
}
impl Runs {
    /// Adds the committed bytes `[from, to)` of the file, which are the
    /// source's bytes from `source` on.
    fn feed(&mut self, from: u64, to: u64, source: u64) {
        match &mut self.open {
            Some((_, end, next)) if *end == from && *next == source => {
                *end = to;
                *next = source + (to - from);
            }
            _ => {
                self.close();
                self.open = Some((from, to, source + (to - from)));
            }
        }
    }
    fn close(&mut self) {
        if let Some((start, end, next)) = self.open.take() {
            if self.runs.len() < BASE_RUNS {
                self.runs.push(BaseRun {
                    offset: start,
                    length: end - start,
                    source_offset: next - (end - start),
                });
            }
        }
    }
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
