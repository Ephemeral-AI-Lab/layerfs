//! Unresolved marker blocks in named files of one root.

use std::io::{self, Write};
use std::str;

use layerfs_telemetry::timer::{Active, TimingScope};

use super::text::{has_markers, MarkerBlock};
use crate::compare::memo::Memo;
use crate::compare::text::{as_text, MAXIMUM_TEXT_BYTES};
use crate::error::{ContentError, ContentResult};
use crate::file::mapping::{PageCache, RangeCursor};
use crate::file::FileView;
use crate::filesystem::tree::entries::TreeTable;
use crate::filesystem::FilesystemRootId;
use crate::object::inode_leaf::{InodeKind, InodeValue};
use crate::object::{AuthenticatedObjects, ObjectId};

/// Bounds what a scan reads past its first NUL or invalid UTF-8 byte (#981);
/// the windows share one mapping walk, so none descends from the root again.
const SCAN_WINDOW_BYTES: u64 = 1 << 20;

/// True when `bytes` are text holding a complete marker block: the one
/// predicate of the scan, of its remembered verdicts and of the merge that
/// seeds them (#272).
pub fn text_has_markers(bytes: &[u8]) -> bool {
    as_text(bytes).is_some_and(has_markers)
}

/// Each named path that is a regular file in `root`, in the given order,
/// with its content root and whether it is text holding a complete marker
/// block. Absent and other paths are skipped. A content root in `known`
/// (sorted by root) is decided by its remembered verdict, with no payload
/// read (#272).
pub fn paths_with_markers(
    reader: &dyn AuthenticatedObjects,
    root: FilesystemRootId,
    paths: &[String],
    known: &[(ObjectId, bool)],
    timing: &TimingScope<'_, Active>,
) -> ContentResult<Vec<(String, ObjectId, bool)>> {
    let scan = Scan::open(reader, root, known, timing)?;
    let mut out = Vec::new();
    for path in paths {
        let Some(serial) = scan.tree.at(&scan.pages, path)? else {
            continue;
        };
        let Some(value) = scan.tree.value(&scan.pages, serial)? else {
            continue;
        };
        if let Some((root, marked)) = scan.file(&value)? {
            out.push((path.clone(), root, marked));
        }
    }
    Ok(out)
}

/// One root's files, decided by their remembered verdicts or by reading them.
pub(super) struct Scan<'a> {
    reader: &'a dyn AuthenticatedObjects,
    /// Lookups share their upper tree pages through one memo (#272); file
    /// payload is read past it, so it never holds file bytes.
    pub(super) pages: Memo<'a>,
    pub(super) tree: TreeTable,
    known: &'a [(ObjectId, bool)],
    timing: &'a TimingScope<'a, Active>,
}

impl<'a> Scan<'a> {
    /// `known` is sorted by root.
    pub(super) fn open(
        reader: &'a dyn AuthenticatedObjects,
        root: FilesystemRootId,
        known: &'a [(ObjectId, bool)],
        timing: &'a TimingScope<'a, Active>,
    ) -> ContentResult<Self> {
        debug_assert!(known.is_sorted_by_key(|&(id, _)| id), "known by root");
        let pages = Memo::new(reader);
        let tree = TreeTable::open(&pages, root)?;
        Ok(Self {
            reader,
            pages,
            tree,
            known,
            timing,
        })
    }

    /// A regular file's content root and whether it holds a complete marker
    /// block; `None` for any other kind.
    pub(super) fn file(&self, value: &InodeValue) -> ContentResult<Option<(ObjectId, bool)>> {
        if value.kind != InodeKind::RegularFile {
            return Ok(None);
        }
        let root = value.content_root;
        let marked = match self.known.binary_search_by_key(&root, |&(id, _)| id) {
            Ok(at) => self.known[at].1,
            Err(_) => self
                .timing
                .child("markers.read")
                .run(|scope| file_has_markers(self.reader, root, scope))?,
        };
        Ok(Some((root, marked)))
    }
}

fn file_has_markers(
    reader: &dyn AuthenticatedObjects,
    root: ObjectId,
    scope: &TimingScope<'_, Active>,
) -> ContentResult<bool> {
    let canonical = scope
        .child("content.acquire")
        .run(|_| reader.read_canonical(root))?;
    let view = FileView::from_canonical(root, canonical)?;
    if let Some(bytes) = view.whole_file_bytes()? {
        return Ok(text_has_markers(bytes));
    }
    let len = view.logical_len();
    if len <= MAXIMUM_TEXT_BYTES {
        let mut bytes = Vec::new();
        scope
            .child("content.traverse")
            .run(|traverse| view.read_range(reader, 0..len, &mut bytes, traverse))?;
        return Ok(text_has_markers(&bytes));
    }

    scope.child("content.traverse").run(|traverse| {
        let state = view.file_state()?.ok_or(ContentError::WrongLogicalRole)?;
        let mut pages = PageCache::new();
        let mut cursor = RangeCursor::new(reader, state, &mut pages, traverse)?;
        // Mapping pages are fetched ahead to the end; payload never is.
        cursor.read_ahead_to(len);
        let mut scan = MarkerScan::default();
        let mut start = 0;
        // A NUL or invalid UTF-8 byte settles the answer: stop after its window.
        while start < len && !scan.binary {
            let end = start.saturating_add(SCAN_WINDOW_BYTES).min(len);
            cursor.read_segment(start..end, &mut scan, &mut pages)?;
            start = end;
        }
        Ok(scan.finished())
    })
}

/// Validates the file as text and drains every range after a complete block,
/// so a late provider error still refuses. The caller stops at the first
/// window with a NUL or invalid UTF-8 byte: no later byte can make it text.
#[derive(Default)]
struct MarkerScan {
    block: MarkerBlock,
    line: [u8; MarkerBlock::LINE_PREFIX],
    line_len: usize,
    utf8: [u8; 4],
    utf8_len: usize,
    binary: bool,
}

impl MarkerScan {
    fn validate_utf8(&mut self, mut bytes: &[u8]) -> bool {
        if self.utf8_len != 0 {
            // An incomplete suffix accepted by from_utf8 starts with a valid
            // leading byte. Finish that character with at most three bytes.
            let width = self.utf8[0].leading_ones() as usize;
            let take = (width - self.utf8_len).min(bytes.len());
            let end = self.utf8_len + take;
            self.utf8[self.utf8_len..end].copy_from_slice(&bytes[..take]);
            if let Err(error) = str::from_utf8(&self.utf8[..end]) {
                self.utf8_len = end;
                return error.error_len().is_none();
            }
            self.utf8_len = 0;
            bytes = &bytes[take..];
        }
        match str::from_utf8(bytes) {
            Ok(_) => true,
            Err(error) if error.error_len().is_none() => {
                let tail = &bytes[error.valid_up_to()..];
                self.utf8[..tail.len()].copy_from_slice(tail);
                self.utf8_len = tail.len();
                true
            }
            Err(_) => false,
        }
    }

    fn finished(mut self) -> bool {
        !self.binary && self.utf8_len == 0 && self.block.line(&self.line[..self.line_len])
    }
}

impl Write for MarkerScan {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.binary || bytes.contains(&0) || !self.validate_utf8(bytes) {
            self.binary = true;
            return Ok(bytes.len());
        }
        if matches!(self.block, MarkerBlock::Complete) {
            return Ok(bytes.len());
        }
        for part in bytes.split_inclusive(|&byte| byte == b'\n') {
            let line_end = part.strip_suffix(b"\n");
            let part = line_end.unwrap_or(part);
            let end = self.line_len + part.len().min(self.line.len() - self.line_len);
            self.line[self.line_len..end].copy_from_slice(&part[..end - self.line_len]);
            self.line_len = end;
            if line_end.is_some() {
                let complete = self.block.line(&self.line[..self.line_len]);
                self.line_len = 0;
                if complete {
                    break;
                }
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
