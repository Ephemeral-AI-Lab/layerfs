//! Exact text edits. A text of at most one window, held to show its changed
//! lines, is searched there and what changed is written once. Any other
//! file is searched, and its tail shifted, window by window.
use super::mutation::{Mutation, Result};
use super::preview::Preview;
use crate::lookup as args;
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_protocol::sdk::SdkValue;
use layerfs_vfs::ViewStat;
use std::fmt::Write;

/// Bytes read or written at a time.
const EDIT_WINDOW: usize = layerfs_overlay::READ_WINDOW;

/// Beyond this many matches, rewrite by window instead of holding
/// more offsets. The limit selects the algorithm, never the input.
const KEPT: usize = 4096;

impl Mutation<'_> {
    /// Replaces `old` with `new` in the file at `path`: its one occurrence,
    /// or with `all` every one; answers how many were replaced. `preview`
    /// takes the lines it changed, as those of the call's change `index`.
    pub(super) fn edit(
        &mut self,
        path: &str,
        [old, new]: [&str; 2],
        all: bool,
        index: usize,
        preview: Option<&mut Preview>,
    ) -> Result<u64> {
        if old.is_empty() {
            return Err(args::invalid("oldText is empty"));
        }
        let file = self.resolve(path)?;
        if file.kind != InodeKind::RegularFile {
            let message = format!("{path} is not a regular file");
            return Err(args::refuse("NotFile", message, SdkValue::Null));
        }
        let shown = preview.as_ref().is_some_and(|preview| preview.open());
        let before = if shown { self.text(path, &file)? } else { None };
        let mut lines = MatchLines::default();
        let (found, occurrences) = match &before {
            Some(text) => {
                let found: Vec<_> = places(text, old).into_iter().map(|at| at as u64).collect();
                let occurrences = found.len() as u64;
                (found, occurrences)
            }
            None => self.scan(path, &file, [old, new], all, &mut lines)?,
        };
        if occurrences == 0 || (!all && occurrences != 1) {
            let (code, message) = match occurrences {
                0 => {
                    let mut message = format!("the old text is not in {path}");
                    if let Some(text) = &before {
                        super::closest::append(&mut message, text, old);
                    }
                    ("NoMatch", message)
                }
                n => {
                    if let Some(text) = &before {
                        lines.observe(text.as_bytes(), 0, &found, old.len());
                    }
                    let locations = lines.describe(old.as_bytes());
                    let message = format!(
                        "the old text occurs {n} times in {path}\n{locations}; replace all of them or give more context"
                    );
                    ("AmbiguousMatch", message)
                }
            };
            let matches = SdkValue::map([("matches", SdkValue::Int(occurrences as i64))]);
            return Err(args::refuse(code, message, matches));
        }
        if old == new {
            return Ok(occurrences);
        }
        let length = file.logical_len as i128
            + (new.len() as i128 - old.len() as i128) * i128::from(occurrences);
        let length = u64::try_from(length).map_err(args::failed)?;
        let after = (before.as_ref())
            .filter(|_| length <= EDIT_WINDOW as u64)
            .map(|text| text.replace(old, new));
        match &after {
            Some(after) => {
                let start = found[0] as usize;
                let end = match old.len() == new.len() {
                    true => found[found.len() - 1] as usize + new.len(),
                    false => after.len(),
                };
                if start < end {
                    self.write_at(file.serial, found[0], &after.as_bytes()[start..end])?;
                }
            }
            None if found.len() as u64 != occurrences => {
                self.rewrite_many(path, &file, [old, new], found[0], length)?;
            }
            None => self.rewrite(file.serial, file.logical_len, &found, old.len() as u64, new)?,
        }
        self.cut(file.serial, Some(file.logical_len), length)?;
        if let Some(preview) = preview {
            let after = after.as_deref().filter(|text| !text.contains('\0'));
            preview.record(path, index, before.as_deref(), after);
        }
        Ok(occurrences)
    }

    /// Only a file larger than a window needs the streaming scan. A
    /// failed read or invalid text ends this edit on the first attempt.
    fn text(&self, path: &str, file: &ViewStat) -> Result<Option<String>> {
        if file.logical_len > EDIT_WINDOW as u64 {
            return Ok(None);
        }
        let bytes = self.read(file.serial, 0, file.logical_len as u32)?;
        if bytes.len() as u64 != file.logical_len {
            return Err(args::failed("edit shortened"));
        }
        let text = String::from_utf8(bytes).map_err(|_| binary(path))?;
        if text.contains('\0') {
            return Err(binary(path));
        }
        Ok(Some(text))
    }

    /// Where `old` occurs in the text `file` at `path`, and how often, read
    /// a window at a time. Unless `all`, `lines` counts the lines of the
    /// matches, and more than one match keeps no places: the edit is
    /// refused, and what is left is only counted and checked to be text.
    fn scan(
        &mut self,
        path: &str,
        file: &ViewStat,
        [old, new]: [&str; 2],
        all: bool,
        lines: &mut MatchLines,
    ) -> Result<(Vec<u64>, u64)> {
        let (mut found, mut occurrences) = (Vec::new(), 0u64);
        self.windows(path, file, old, [0, 0], |_, start, bytes, matches| {
            let first = found.len();
            occurrences += matches.len() as u64;
            if !all || (old != new && occurrences <= KEPT as u64) {
                found.extend(matches.iter().map(|&at| start + at as u64));
            } else if old != new && found.is_empty() {
                // The first window with matches already exceeds KEPT.
                found.push(start + matches[0] as u64);
            }
            if !all {
                lines.observe(bytes, start, &found[first..], old.len());
                if occurrences > 1 {
                    found.clear();
                }
            }
            Ok(())
        })?;
        Ok((found, occurrences))
    }

    /// Visit disjoint prefixes of the original text. No match or UTF-8
    /// character straddles two visits. The text begins at 'origin' after
    /// making room for a growing replacement.
    fn windows(
        &mut self,
        path: &str,
        file: &ViewStat,
        old: &str,
        [origin, first]: [u64; 2],
        mut visit: impl FnMut(&mut Self, u64, &mut [u8], &[usize]) -> Result<()>,
    ) -> Result<()> {
        // The bytes from `start` to `offset`: those read last, and those
        // before them which a match or a character may begin with.
        let (mut held, mut start, mut offset) = (Vec::new(), first, first);
        while offset < file.logical_len {
            let count = (file.logical_len - offset).min(EDIT_WINDOW as u64);
            let bytes = self.read(file.serial, origin + offset, count as u32)?;
            if bytes.is_empty() {
                return Err(args::failed("edit shortened"));
            }
            offset += bytes.len() as u64;
            held.extend_from_slice(&bytes);
            let last = offset >= file.logical_len;
            // An old text longer than a window is not searched for in what
            // stays held at every window.
            if held.len() / 2 < old.len() && !last {
                continue;
            }
            let text = match std::str::from_utf8(&held) {
                Err(e) if e.error_len().is_none() && !last => {
                    std::str::from_utf8(&held[..e.valid_up_to()])
                }
                text => text,
            };
            let text = text
                .ok()
                .filter(|text| !text.contains('\0'))
                .ok_or_else(|| binary(path))?;
            let matches = places(text, old);
            let end = matches.last().map_or(0, |at| at + old.len());
            // A partial match can start in the retained suffix. At EOF
            // the last visit also consumes the unmatched tail.
            let mut keep = if last {
                text.len()
            } else {
                end.max(text.len().saturating_sub(old.len() - 1))
            };
            while !text.is_char_boundary(keep) {
                keep += 1;
            }
            visit(self, start, &mut held[..keep], &matches)?;
            held.drain(..keep);
            start += keep as u64;
        }
        Ok(())
    }

    /// A dense replacement has already been fully validated and counted.
    /// For growth, move the input right once, high addresses first. The
    /// excess output of any prefix cannot exceed the total growth, so a
    /// forward rewrite never overwrites the next unread byte. This keeps
    /// the original leftmost non-overlapping matches in both directions.
    fn rewrite_many(
        &mut self,
        path: &str,
        file: &ViewStat,
        [old, new]: [&str; 2],
        first: u64,
        length: u64,
    ) -> Result<()> {
        let origin = length.saturating_sub(file.logical_len);
        if origin != 0 {
            let mut end = file.logical_len;
            while end > first {
                let at = first.max(end.saturating_sub(EDIT_WINDOW as u64));
                let bytes = self.read(file.serial, at, (end - at) as u32)?;
                if bytes.len() as u64 != end - at {
                    return Err(args::failed("edit shortened"));
                }
                self.write_at(file.serial, at + origin, &bytes)?;
                end = at;
            }
        }

        let mut output = Vec::with_capacity(layerfs_overlay::WRITE_WINDOW);
        let mut written = first;
        self.windows(
            path,
            file,
            old,
            [origin, first],
            |mutation, start, bytes, matches| {
                if old.len() == new.len() {
                    // Coalesce adjacent matches only. Writing unchanged gaps
                    // can exhaust the overlay even when the edits fit.
                    for run in matches.chunk_by(|a, b| *a + old.len() == *b) {
                        for &at in run {
                            bytes[at..at + old.len()].copy_from_slice(new.as_bytes());
                        }
                        let begin = run[0];
                        let end = begin + run.len() * old.len();
                        mutation.write_at(file.serial, start + begin as u64, &bytes[begin..end])?;
                    }
                    written += bytes.len() as u64;
                    return Ok(());
                }
                let mut append = |mut part: &[u8]| -> Result<()> {
                    while !part.is_empty() {
                        let room = layerfs_overlay::WRITE_WINDOW - output.len();
                        let (piece, rest) = part.split_at(room.min(part.len()));
                        output.extend_from_slice(piece);
                        if output.len() == layerfs_overlay::WRITE_WINDOW {
                            mutation.write_at(file.serial, written, &output)?;
                            written += output.len() as u64;
                            output.clear();
                        }
                        part = rest;
                    }
                    Ok(())
                };
                let mut from = 0;
                for &at in matches {
                    append(&bytes[from..at])?;
                    append(new.as_bytes())?;
                    from = at + old.len();
                }
                append(&bytes[from..])
            },
        )?;
        if written + output.len() as u64 != length {
            return Err(args::failed("edit length changed"));
        }
        if !output.is_empty() {
            self.write_at(file.serial, written, &output)?;
        }
        Ok(())
    }

    /// Replaces the `old`-long text at each of `found` (in order, apart)
    /// with `new` in one pass over the file: shifted left from the front
    /// when the file shrinks, shifted right from the back when it grows,
    /// so no byte is overwritten before it is read.
    fn rewrite(&mut self, serial: u64, len: u64, found: &[u64], old: u64, new: &str) -> Result<()> {
        let delta = new.len() as i128 - old as i128;
        // segment k runs from the end of match k-1 to match k (the last one
        // to the end of the file); it moves by `delta * k`
        let segment = |k: usize| {
            let start = if k == 0 { 0 } else { found[k - 1] + old };
            (start, found.get(k).copied().unwrap_or(len))
        };
        let moved = |at: u64, k: usize| (at as i128 + delta * k as i128) as u64;
        match delta.cmp(&0) {
            std::cmp::Ordering::Less => {
                for k in 0..=found.len() {
                    let (mut start, end) = segment(k);
                    while k > 0 && start < end {
                        let count = (EDIT_WINDOW as u64).min(end - start);
                        let bytes = self.read(serial, start, count as u32)?;
                        if bytes.len() as u64 != count {
                            return Err(args::failed("edit shortened"));
                        }
                        self.write_at(serial, moved(start, k), &bytes)?;
                        start += count;
                    }
                    if k < found.len() {
                        self.write_at(serial, moved(found[k], k), new.as_bytes())?;
                    }
                }
            }
            std::cmp::Ordering::Greater => {
                for k in (0..=found.len()).rev() {
                    if k < found.len() {
                        self.write_at(serial, moved(found[k], k), new.as_bytes())?;
                    }
                    let (start, mut end) = segment(k);
                    while k > 0 && end > start {
                        let from = start.max(end.saturating_sub(EDIT_WINDOW as u64));
                        let bytes = self.read(serial, from, (end - from) as u32)?;
                        if bytes.len() as u64 != end - from {
                            return Err(args::failed("edit shortened"));
                        }
                        self.write_at(serial, moved(from, k), &bytes)?;
                        end = from;
                    }
                }
            }
            std::cmp::Ordering::Equal => {
                for at in found {
                    self.write_at(serial, *at, new.as_bytes())?;
                }
            }
        }
        Ok(())
    }
}

/// Where `old` occurs in `text`, apart, as `str::match_indices` answers.
/// That compares at every byte when `old` holds most letters; this only
/// where a character of `old` occurs that is no space and, if there is one,
/// no lower-case letter. In a text that repeats, the time would grow with
/// both lengths multiplied: once as many bytes agreed in vain as `text` has,
/// `match_indices` searches the rest, in one pass whatever the two hold.
fn places(text: &str, old: &str) -> Vec<usize> {
    let (before, sought) = (old.char_indices())
        .min_by_key(|(_, c)| (c.is_whitespace(), c.is_ascii_lowercase()))
        .unwrap_or_default();
    let (mut found, mut end, mut vain) = (Vec::new(), 0, 0);
    for (at, _) in text.match_indices(sought) {
        let Some(start) = at.checked_sub(before).filter(|start| *start >= end) else {
            continue;
        };
        let pairs = text.as_bytes()[start..].iter().zip(old.as_bytes());
        let agree = pairs.take_while(|(here, old)| here == old).count();
        if agree == old.len() {
            found.push(start);
            end = start + agree;
            continue;
        }
        vain += agree;
        if vain > text.len() {
            found.extend(text[end..].match_indices(old).map(|(at, _)| end + at));
            break;
        }
    }
    found
}

/// Count LF through the end of each match, the point known to be in the
/// bytes observed. All matches span the same number of line breaks.
#[derive(Default)]
struct MatchLines {
    breaks: u64,
    ends: [u64; SHOWN + 1],
    count: usize,
}

const SHOWN: usize = 8;

impl MatchLines {
    fn observe(&mut self, bytes: &[u8], offset: u64, starts: &[u64], len: usize) {
        if self.count > SHOWN {
            return;
        }
        let mut from = 0;
        for &start in starts {
            let end = (start + len as u64 - offset) as usize;
            self.breaks += newlines(&bytes[from..end]);
            from = end;
            if self.ends[..self.count].last() != Some(&self.breaks) {
                self.ends[self.count] = self.breaks;
                self.count += 1;
                if self.count > SHOWN {
                    return;
                }
            }
        }
        self.breaks += newlines(&bytes[from..]);
    }

    fn describe(&self, pattern: &[u8]) -> String {
        let span = newlines(pattern);
        if self.count == 1 {
            return format!("all on line {}", self.ends[0] - span + 1);
        }
        let mut message = String::from("at lines ");
        for (i, end) in self.ends[..self.count.min(SHOWN)].iter().enumerate() {
            if i != 0 {
                message.push_str(", ");
            }
            let _ = write!(message, "{}", end - span + 1);
        }
        if self.count > SHOWN {
            message.push_str(", ...");
        }
        message
    }
}

fn newlines(bytes: &[u8]) -> u64 {
    // Reduce short blocks in bytes before widening the sum. A block
    // contributes at most 128, even when every byte is LF.
    bytes
        .chunks(128)
        .map(|block| block.iter().map(|&b| u8::from(b == b'\n')).sum::<u8>() as u64)
        .sum()
}

fn binary(path: &str) -> layerfs_protocol::sdk::SdkRefusal {
    let message = format!("{path} is not UTF-8 text");
    args::refuse("Binary", message, SdkValue::Null)
}
