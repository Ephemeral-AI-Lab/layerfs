//! Exact text edits scan first, then shift the tail: committed bytes of the
//! file's own base by reference, every other byte through bounded windows.
use super::mutation::{Mutation, Result};
use crate::lookup as args;
use layerfs_protocol::sdk::SdkValue;
use layerfs_vfs::{BaseRun, Operation};
use std::fmt::Write;

impl Mutation<'_> {
    /// Replaces `old` with `new` in the file at `path`: its one occurrence,
    /// or with `all` every one; answers how many were replaced.
    pub fn edit(
        &mut self,
        path: &str,
        old: &str,
        new: &str,
        all: bool,
        before: Option<&str>,
    ) -> Result<u64> {
        if old.is_empty() {
            return Err(args::invalid("oldText is empty"));
        }
        let file = self.resolve(path)?;
        if file.kind != layerfs_content::object::inode_leaf::InodeKind::RegularFile {
            let message = format!("{path} is not a regular file");
            return Err(args::refuse("NotFile", message, SdkValue::Null));
        }
        let pattern = old.as_bytes();
        let mut failure = vec![0; pattern.len()];
        for i in 1..pattern.len() {
            let mut j = failure[i - 1];
            while j > 0 && pattern[i] != pattern[j] {
                j = failure[j - 1];
            }
            if pattern[i] == pattern[j] {
                j += 1;
            }
            failure[i] = j;
        }
        let (mut offset, mut state, mut found, mut utf8) = (0u64, 0usize, Vec::new(), Vec::new());
        let mut lines = MatchLines::default();
        let mut occurrences = 0u64;
        // Stretches of committed base bytes, learned only when the length changes.
        let shifting = old.len() != new.len();
        let mut committed: Vec<BaseRun> = Vec::new();
        let initial = pattern[0];
        const EDIT_WINDOW: u32 = layerfs_overlay::READ_WINDOW as u32;
        while offset < file.logical_len {
            let bytes = if shifting {
                let (bytes, window) = self.read_base(file.serial, offset, EDIT_WINDOW)?;
                for run in window {
                    match committed.last_mut() {
                        Some(last)
                            if last.offset + last.length == run.offset
                                && last.source_offset + last.length == run.source_offset =>
                        {
                            last.length += run.length;
                        }
                        _ => committed.push(run),
                    }
                }
                bytes
            } else {
                self.read(file.serial, offset, EDIT_WINDOW)?
            };
            if bytes.is_empty() {
                return Err(args::failed("edit shortened"));
            }
            utf8.extend_from_slice(&bytes);
            let valid = match std::str::from_utf8(&utf8) {
                Ok(_) => utf8.len(),
                Err(e)
                    if e.error_len().is_none()
                        && offset + (bytes.len() as u64) < file.logical_len =>
                {
                    e.valid_up_to()
                }
                Err(_) => return Err(binary(path)),
            };
            if utf8.contains(&0) {
                return Err(binary(path));
            }
            utf8.drain(..valid);
            let first = found.len();
            for (i, byte) in bytes.iter().enumerate() {
                if state == 0 && *byte != initial {
                    continue;
                }
                while state > 0 && *byte != pattern[state] {
                    state = failure[state - 1];
                }
                if *byte == pattern[state] {
                    state += 1;
                }
                if state == pattern.len() {
                    found.push(offset + i as u64 + 1 - pattern.len() as u64);
                    state = 0;
                }
            }
            // With a preview, count lines only on refusal. Otherwise use the
            // windows already in hand, even for a match spanning two windows.
            occurrences += (found.len() - first) as u64;
            if !all && before.is_none() {
                lines.observe(&bytes, offset, &found[first..], pattern.len());
                // Ambiguous already. Keep counting and checking for binary
                // data, but never retain past windows of unusable offsets.
                if occurrences > 1 {
                    found.clear();
                }
            }
            offset += bytes.len() as u64;
        }
        if occurrences == 0 || (!all && occurrences != 1) {
            let (code, message) = match occurrences {
                0 => {
                    let mut message = format!("the old text is not in {path}");
                    if let Some(text) = before {
                        super::closest::append(&mut message, text, old);
                    }
                    ("NoMatch", message)
                }
                n => {
                    if let Some(text) = before {
                        lines.observe(text.as_bytes(), 0, &found, pattern.len());
                    }
                    let locations = lines.describe(pattern);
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
            return Ok(found.len() as u64);
        }
        let length = file.logical_len as i128
            + (new.len() as i128 - old.len() as i128) * found.len() as i128;
        let length = u64::try_from(length).map_err(args::failed)?;
        self.rewrite(
            file.serial,
            file.logical_len,
            &found,
            old.len() as u64,
            new,
            &committed,
        )?;
        self.apply(Operation::SetAttributes {
            serial: file.serial,
            mode: None,
            mtime: None,
            size: Some(length),
        })?;
        Ok(found.len() as u64)
    }

    /// Replaces the `old`-long text at each of `found` (in order, apart)
    /// with `new` in one pass over the file: shifted left from the front
    /// when the file shrinks, shifted right from the back when it grows,
    /// so no byte is overwritten before it is read. A segment that moves
    /// keeps its committed base bytes by reference.
    fn rewrite(
        &mut self,
        serial: u64,
        len: u64,
        found: &[u64],
        old: u64,
        new: &str,
        committed: &[BaseRun],
    ) -> Result<()> {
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
                    let (start, end) = segment(k);
                    if k > 0 {
                        self.shift(serial, start, end, delta * k as i128, committed, true)?;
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
                    let (start, end) = segment(k);
                    if k > 0 {
                        self.shift(serial, start, end, delta * k as i128, committed, false)?;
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

    /// Moves the file's bytes `[start, end)` by `delta`: stretches of
    /// committed base bytes are kept by reference at their new offset, every
    /// other byte is copied. `forward` takes the stretches from the front,
    /// as a move to the left needs, and otherwise from the back.
    fn shift(
        &mut self,
        serial: u64,
        start: u64,
        end: u64,
        delta: i128,
        committed: &[BaseRun],
        forward: bool,
    ) -> Result<()> {
        // The stretches in file order: committed base bytes with their
        // source offset, and the bytes between them.
        let mut parts = Vec::new();
        let first = committed.partition_point(|run| run.offset + run.length <= start);
        let mut at = start;
        for run in committed[first..].iter().take_while(|run| run.offset < end) {
            let from = run.offset.max(start);
            let to = (run.offset + run.length).min(end);
            if at < from {
                parts.push((at, from, None));
            }
            parts.push((from, to, Some(run.source_offset + (from - run.offset))));
            at = to;
        }
        if at < end {
            parts.push((at, end, None));
        }
        if !forward {
            parts.reverse();
        }
        for (from, to, source) in parts {
            match source {
                None => self.move_bytes(serial, from, to, delta, forward)?,
                Some(source) => self.keep(serial, from, to, delta, source)?,
            }
        }
        Ok(())
    }

    /// Moves the file's committed base bytes `[from, to)`, which are the
    /// base's bytes from `source`, by `delta`: the whole cells of their new
    /// place become one reference piece and the ragged ends, each under one
    /// cell, are copied. A stretch that holds no whole cell is copied.
    fn keep(&mut self, serial: u64, from: u64, to: u64, delta: i128, source: u64) -> Result<()> {
        const CELL: u64 = layerfs_overlay::CELL_BYTES as u64;
        let (moved_from, moved_to) = ((from as i128 + delta) as u64, (to as i128 + delta) as u64);
        let (first, last) = (moved_from.div_ceil(CELL) * CELL, moved_to / CELL * CELL);
        if first >= last {
            return self.move_bytes(serial, from, to, delta, delta < 0);
        }
        let (lead, trail) = (first - moved_from, moved_to - last);
        // Both ends are read before either is written at its new place.
        let head = match lead {
            0 => None,
            lead => Some(self.read(serial, from, lead as u32)?),
        };
        let tail = match trail {
            0 => None,
            trail => Some(self.read(serial, to - trail, trail as u32)?),
        };
        if let Some(head) = head {
            self.write_at(serial, moved_from, &head)?;
        }
        let root = self.committed(serial)?;
        self.reference(serial, first, last - first, root, source + lead)?;
        if let Some(tail) = tail {
            self.write_at(serial, last, &tail)?;
        }
        Ok(())
    }

    /// Moves the file's bytes `[from, to)` by `delta` in bounded windows,
    /// from the front when `forward` and from the back otherwise.
    fn move_bytes(
        &mut self,
        serial: u64,
        from: u64,
        to: u64,
        delta: i128,
        forward: bool,
    ) -> Result<()> {
        const EDIT_WINDOW: u64 = layerfs_overlay::READ_WINDOW as u64;
        let moved = |at: u64| (at as i128 + delta) as u64;
        if forward {
            let mut at = from;
            while at < to {
                let count = EDIT_WINDOW.min(to - at);
                let bytes = self.read(serial, at, count as u32)?;
                self.write_at(serial, moved(at), &bytes)?;
                at += count;
            }
        } else {
            let mut end = to;
            while end > from {
                let at = from.max(end.saturating_sub(EDIT_WINDOW));
                let bytes = self.read(serial, at, (end - at) as u32)?;
                self.write_at(serial, moved(at), &bytes)?;
                end = at;
            }
        }
        Ok(())
    }
}

/// Count LF through the end of each match, the point known to be in
/// this window. All matches span the same number of line breaks.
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
