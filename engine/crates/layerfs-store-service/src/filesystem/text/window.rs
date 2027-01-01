//! Bounded text scanning at immutable roots: a file's text arrives in whole
//! blocks, checked as before, and a buffer-wide line scanner splits it.
use crate::lookup as args;
use layerfs_content::{
    file::FileView,
    filesystem::tree::entries::EntryFacts,
    object::{batch::ReadBudget, inode_leaf::InodeKind},
    AuthenticatedObjects,
};
use layerfs_protocol::sdk::SdkRefusal;

pub use super::super::tree::walk::{walk, Walker};

pub const BYTES: usize = 48 * 1024;
pub const LINES: usize = 2000;

/// The window a NUL or invalid UTF-8 is found in: the scan stops at the same
/// window boundary as the window-at-a-time scan it replaced (#352 F-035).
const WINDOW: u64 = 16 * 1024;
/// Bytes of text handed on at once from a chunked file's read pass.
const BLOCK: u64 = 16 * WINDOW;

/// One logical LF-delimited line. A final LF belongs to this line, not a new one.
#[derive(Clone)]
pub struct Line {
    pub text: String,
    pub bytes: u64,
    /// Exact logical byte offset in the file immediately after this line.
    pub end_offset: u64,
    pub truncated: bool,
    pub matched: bool,
}

/// The line being scanned: its number, shown prefix and length so far.
pub(super) struct Open {
    pub number: u64,
    head: Vec<u8>,
    pub length: usize,
}
impl Open {
    pub fn from_line(number: u64) -> Self {
        Self {
            number,
            head: Vec::new(),
            length: 0,
        }
    }
    /// Appends a part of the line, keeping its first `prefix` bytes.
    pub fn take(&mut self, part: &[u8], prefix: usize) {
        let room = prefix.saturating_sub(self.head.len()).min(part.len());
        self.head.extend_from_slice(&part[..room]);
        self.length += part.len();
    }
    /// Forgets the line's parts: it ended unreported.
    pub fn clear(&mut self) {
        self.head.clear();
        self.length = 0;
    }
    /// The finished line; the next one starts empty.
    pub fn finish(&mut self, matched: bool, end_offset: u64) -> Line {
        let line = line(&mut self.head, self.length, end_offset, matched);
        self.length = 0;
        line
    }
}

/// LF bytes in `bytes`, counted over the whole slice at once.
pub(super) fn newlines(bytes: &[u8]) -> u64 {
    super::bytes_scan::count_byte(b'\n', bytes) as u64
}

/// The position just after the last LF in `bytes`, if any.
pub(super) fn after_last_newline(bytes: &[u8]) -> Option<usize> {
    super::bytes_scan::rfind_byte(b'\n', bytes).map(|i| i + 1)
}

/// The position after the `count`th LF in `bytes`, or `None` with the LFs it
/// holds when it has fewer.
fn skip(bytes: &[u8], count: u64) -> Result<usize, u64> {
    let (mut seen, mut done) = (0, 0);
    for part in bytes.chunks(4096) {
        let here = newlines(part);
        if seen + here < count {
            seen += here;
            done += part.len();
            continue;
        }
        for (i, &byte) in part.iter().enumerate() {
            if byte == b'\n' {
                seen += 1;
                if seen == count {
                    return Ok(done + i + 1);
                }
            }
        }
    }
    Err(seen)
}

/// Logical payload actually delivered, and whether the request byte budget ended the scan.
pub struct Scan {
    pub bytes: u64,
    pub exhausted: bool,
}

/// Streams admitted text starting at `start_offset` (which must lie on a UTF-8
/// character boundary, e.g. 0 or just after LF), keeping the same absolute
/// 16 KiB window validation and early-stop semantics as a scan from offset 0.
pub(super) fn texts_bounded_from(
    reader: &dyn AuthenticatedObjects,
    entry: &EntryFacts,
    view: Option<FileView>,
    start_offset: u64,
    budget: u64,
    mut visit: impl FnMut(&str) -> Result<bool, SdkRefusal>,
) -> Result<Scan, SdkRefusal> {
    if entry.value.kind != InodeKind::RegularFile {
        return Err(args::refuse(
            if entry.value.kind == InodeKind::Directory {
                "IsDirectory"
            } else {
                "NotFile"
            },
            "expected a regular file",
            layerfs_protocol::sdk::SdkValue::Null,
        ));
    }
    // The root is read and classified once.
    let view = match view {
        Some(view) => view,
        None => crate::telemetry::timed("sdk.lines", |timing| {
            FileView::open(
                reader,
                entry.value.content_root,
                timing.child("content.read"),
            )
        })
        .map_err(args::content)?,
    };
    let size = view.logical_len();
    if start_offset > size {
        return Err(args::invalid("resume offset exceeds file size"));
    }
    if start_offset == size {
        return Ok(Scan {
            bytes: 0,
            exhausted: false,
        });
    }
    let end = size.min(start_offset.saturating_add(budget));
    // A whole-file payload is already resident; only the admitted range is scanned.
    if let Some(payload) = view.whole_file_bytes().map_err(args::content)? {
        let slice = &payload[start_offset as usize..end as usize];
        let (text, bad) = checked(slice, start_offset, size, end == size);
        let stopped = !visit(text)?;
        let scanned = end - start_offset;
        return if stopped || !bad {
            Ok(Scan {
                bytes: scanned,
                exhausted: end < size && !stopped,
            })
        } else {
            Err(scan_error(binary(), scanned))
        };
    }
    let mut feed = Feed {
        pending: Vec::new(),
        from: start_offset,
        size,
        visit: &mut visit,
        end: None,
        received: 0,
        // For a resumed page, test for a full response after the partial
        // starting window and one complete window. A sparse match can then
        // return to the ordinary delivery size without a new Store fetch.
        first_delivery: if start_offset == 0 {
            BLOCK
        } else {
            2 * WINDOW - start_offset % WINDOW
        },
    };
    // The pass's time includes the scan of what it delivers.
    let read = crate::telemetry::timed("sdk.lines", |timing| {
        timing.child("content.read").run(|scope| {
            view.read_range_within(
                reader,
                start_offset..end,
                &mut feed,
                ReadBudget::SMALL,
                scope,
            )
        })
    });
    if let Some(result) = feed.end.take() {
        result.map_err(|error| scan_error(error, feed.received))?;
        return Ok(Scan {
            bytes: feed.received,
            exhausted: false,
        });
    }
    read.map_err(args::content)?;
    feed.deliver(end == size);
    let exhausted = end < size && feed.end.is_none();
    feed.end
        .unwrap_or(Ok(()))
        .map_err(|error| scan_error(error, feed.received))?;
    Ok(Scan {
        bytes: feed.received,
        exhausted,
    })
}

/// Delivered-byte accounting belongs to the internal grep scanner, not public refusals.
pub(super) fn without_scan_detail(mut error: SdkRefusal) -> SdkRefusal {
    if error.code == "Binary" {
        error.detail = layerfs_protocol::sdk::SdkValue::Null;
    }
    error
}

fn scan_error(mut error: SdkRefusal, bytes: u64) -> SdkRefusal {
    if error.code == "Binary" {
        error.detail = layerfs_protocol::sdk::SdkValue::map([(
            "bytesScanned",
            layerfs_protocol::sdk::SdkValue::Int(bytes as i64),
        )]);
    }
    error
}

/// The sink of a file's single read pass: bytes not yet handed on, from file
/// offset `from`, and how the scan ended when it ended early.
struct Feed<'v> {
    pending: Vec<u8>,
    from: u64,
    size: u64,
    visit: &'v mut dyn FnMut(&str) -> Result<bool, SdkRefusal>,
    end: Option<Result<(), SdkRefusal>>,
    received: u64,
    first_delivery: u64,
}

impl Feed<'_> {
    /// Hands on the checked text; false, with `end` set, when the scan ends.
    fn deliver(&mut self, last: bool) -> bool {
        let (text, bad) = checked(&self.pending, self.from, self.size, last);
        let length = text.len();
        match (self.visit)(text) {
            Err(refusal) => self.end = Some(Err(refusal)),
            Ok(false) => self.end = Some(Ok(())),
            Ok(true) if bad => self.end = Some(Err(binary())),
            Ok(true) => {
                self.pending.drain(..length);
                self.from += length as u64;
                return true;
            }
        }
        false
    }
}

impl std::io::Write for Feed<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.received += bytes.len() as u64;
        self.pending.extend_from_slice(bytes);
        if self.pending.len() as u64 >= self.first_delivery {
            self.first_delivery = BLOCK;
            if !self.deliver(false) {
                // Ends the read pass; `end` says why.
                return Err(std::io::Error::other("scan ended"));
            }
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The text of `bytes`, which start at file offset `from` on a character
/// boundary, that may be handed on, and whether a NUL or invalid UTF-8 ends
/// the scan after it. `last` when `bytes` reach the file's end.
///
/// The window-at-a-time scan failed in the first window holding a NUL, or
/// whose text so far was decisively invalid UTF-8, or, for a character left
/// incomplete, the file's last window; the text ends where that window
/// starts. Otherwise text is handed on only through the last whole window,
/// since a NUL later in a window fails it.
pub(super) fn checked(bytes: &[u8], from: u64, size: u64, last: bool) -> (&str, bool) {
    let window = |at: usize| (from + at as u64) / WINDOW;
    let start = |w: u64| (w * WINDOW).saturating_sub(from) as usize;
    let (bad, valid) = match super::bytes_scan::ascii_no_nul(bytes, false) {
        Ok(()) => (None, bytes.len()),
        Err(prefix) => {
            let tail = &bytes[prefix..];
            let mut bad = super::bytes_scan::find_byte(0, tail).map(|off| window(prefix + off));
            let valid = match std::str::from_utf8(tail) {
                Ok(_) => bytes.len(),
                Err(error) => {
                    let at = prefix + error.valid_up_to();
                    let found = match error.error_len() {
                        None if !last => None,
                        None => Some((size - 1) / WINDOW),
                        // Decided in the window holding the sequence's start, or else
                        // by its next byte, the first of the next window.
                        Some(_) => {
                            let w = window(at);
                            let end = start(w + 1).min(bytes.len());
                            match std::str::from_utf8(&bytes[at..end]) {
                                Err(error) if error.error_len().is_some() => Some(w),
                                _ => Some(w + 1),
                            }
                        }
                    };
                    if let Some(found) = found {
                        bad = Some(bad.map_or(found, |nul| nul.min(found)));
                    }
                    at
                }
            };
            (bad, valid)
        }
    };
    let end = match bad {
        Some(w) => start(w),
        None if last => bytes.len(),
        None => start(window(bytes.len())),
    }
    .min(valid);
    // The text stops at a character boundary; what lies past it up to the
    // failing window holds no LF, so no reported line is lost.
    let text = match std::str::from_utf8(&bytes[..end]) {
        Ok(text) => text,
        Err(error) => std::str::from_utf8(&bytes[..error.valid_up_to()]).unwrap_or_default(),
    };
    (text, bad.is_some())
}

/// Scans with bounded buffers, including huge lines: every line from line
/// `from` on, in order, until `visit` stops. Earlier lines are only counted.
pub fn lines(
    reader: &dyn AuthenticatedObjects,
    entry: &EntryFacts,
    prefix: usize,
    from: u64,
    visit: impl FnMut(u64, Line) -> Result<bool, SdkRefusal>,
) -> Result<(), SdkRefusal> {
    lines_bounded(reader, entry, prefix, from, u64::MAX, visit).map(|_| ())
}

/// [`lines`] resumed at a verified `(start_offset, start_line)` line boundary
/// with an optional prefetched [`FileView`].
#[allow(clippy::too_many_arguments)]
pub fn lines_from(
    reader: &dyn AuthenticatedObjects,
    entry: &EntryFacts,
    view: Option<FileView>,
    start_offset: u64,
    start_line: u64,
    prefix: usize,
    from: u64,
    visit: impl FnMut(u64, Line) -> Result<bool, SdkRefusal>,
) -> Result<(), SdkRefusal> {
    lines_in_from(
        reader,
        entry,
        view,
        start_offset,
        start_line,
        prefix,
        from,
        u64::MAX,
        visit,
    )
    .map(|_| ())
}

/// Same line semantics with an admitted logical read prefix, never a file-size cap.
pub fn lines_bounded(
    reader: &dyn AuthenticatedObjects,
    entry: &EntryFacts,
    prefix: usize,
    from: u64,
    budget: u64,
    visit: impl FnMut(u64, Line) -> Result<bool, SdkRefusal>,
) -> Result<Scan, SdkRefusal> {
    lines_in_from(reader, entry, None, 0, 1, prefix, from, budget, visit)
}

/// Scan a file starting at known `(start_offset, start_line)` line boundary.
#[allow(clippy::too_many_arguments)]
pub(super) fn lines_in_from(
    reader: &dyn AuthenticatedObjects,
    entry: &EntryFacts,
    view: Option<FileView>,
    start_offset: u64,
    start_line: u64,
    prefix: usize,
    from: u64,
    budget: u64,
    mut visit: impl FnMut(u64, Line) -> Result<bool, SdkRefusal>,
) -> Result<Scan, SdkRefusal> {
    lines_in_from_borrowed(
        reader,
        entry,
        view,
        start_offset,
        start_line,
        prefix,
        from,
        budget,
        |n, text, bytes, end_offset, truncated| {
            visit(
                n,
                Line {
                    text: text.to_owned(),
                    bytes: bytes as u64,
                    end_offset,
                    truncated,
                    matched: true,
                },
            )
        },
    )
}

/// Scans lines borrowing whole-chunk lines directly from `text` and reusing
/// `Open::head` across cross-chunk lines instead of allocating per line.
#[allow(clippy::too_many_arguments)]
pub(super) fn lines_in_from_borrowed(
    reader: &dyn AuthenticatedObjects,
    entry: &EntryFacts,
    view: Option<FileView>,
    start_offset: u64,
    start_line: u64,
    prefix: usize,
    from: u64,
    budget: u64,
    mut visit: impl FnMut(u64, &str, usize, u64, bool) -> Result<bool, SdkRefusal>,
) -> Result<Scan, SdkRefusal> {
    let (mut open, mut stopped, mut offset) = (Open::from_line(start_line), false, start_offset);
    let scan = texts_bounded_from(reader, entry, view, start_offset, budget, |text| {
        let bytes = text.as_bytes();
        let chunk_start = offset;
        offset += bytes.len() as u64;
        let mut at = 0;
        while at < bytes.len() {
            if open.number < from {
                match skip(&bytes[at..], from - open.number) {
                    Ok(next) => {
                        open.number = from;
                        at += next;
                    }
                    Err(seen) => {
                        open.number += seen;
                        at = bytes.len();
                    }
                }
                continue;
            }
            match super::bytes_scan::find_byte(b'\n', &bytes[at..]) {
                Some(i) => {
                    let full_len;
                    let keep;
                    let end_offset = chunk_start + (at + i + 1) as u64;
                    if open.length == 0 {
                        full_len = i + 1;
                        let mut valid = full_len.min(prefix);
                        while !text.is_char_boundary(at + valid) {
                            valid -= 1;
                        }
                        keep = visit(
                            open.number,
                            &text[at..at + valid],
                            full_len,
                            end_offset,
                            valid < full_len,
                        )?;
                    } else {
                        open.take(&bytes[at..at + i + 1], prefix);
                        full_len = open.length;
                        let end = match std::str::from_utf8(&open.head) {
                            Ok(_) => open.head.len(),
                            Err(e) => e.valid_up_to(),
                        };
                        let shown =
                            std::str::from_utf8(&open.head[..end]).expect("validated prefix");
                        keep = visit(open.number, shown, full_len, end_offset, end < full_len)?;
                        open.clear();
                    }
                    if !keep {
                        stopped = true;
                        return Ok(false);
                    }
                    open.number += 1;
                    at += i + 1;
                }
                None => {
                    open.take(&bytes[at..], prefix);
                    at = bytes.len();
                }
            }
        }
        Ok(true)
    })
    .map_err(without_scan_detail)?;
    if !stopped && open.length > 0 {
        let full_len = open.length;
        let end = match std::str::from_utf8(&open.head) {
            Ok(_) => open.head.len(),
            Err(e) => e.valid_up_to(),
        };
        let shown = std::str::from_utf8(&open.head[..end]).expect("validated prefix");
        visit(
            open.number,
            shown,
            full_len,
            offset,
            (end < full_len) | scan.exhausted,
        )?;
        open.clear();
    }
    Ok(scan)
}

pub(super) fn binary() -> SdkRefusal {
    args::refuse(
        "Binary",
        "text contains NUL or invalid UTF-8",
        layerfs_protocol::sdk::SdkValue::Null,
    )
}

fn line(bytes: &mut Vec<u8>, length: usize, end_offset: u64, matched: bool) -> Line {
    let mut shown = std::mem::take(bytes);
    let end = match std::str::from_utf8(&shown) {
        Ok(_) => shown.len(),
        Err(e) => e.valid_up_to(),
    };
    shown.truncate(end);
    Line {
        bytes: length as u64,
        end_offset,
        text: String::from_utf8(shown).expect("validated prefix"),
        truncated: end < length,
        matched,
    }
}
