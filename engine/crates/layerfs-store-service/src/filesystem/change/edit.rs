//! Exact text edits scan first, then shift the tail through bounded byte windows.
use super::mutation::{Mutation, Result};
use crate::lookup as args;
use layerfs_protocol::sdk::SdkValue;
use layerfs_vfs::Operation;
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
        let initial = pattern[0];
        const EDIT_WINDOW: u32 = layerfs_overlay::READ_WINDOW as u32;
        while offset < file.logical_len {
            let bytes = self.read(file.serial, offset, EDIT_WINDOW)?;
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
        self.rewrite(file.serial, file.logical_len, &found, old.len() as u64, new)?;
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
                    const EDIT_WINDOW: u64 = layerfs_overlay::READ_WINDOW as u64;
                    while k > 0 && start < end {
                        let count = EDIT_WINDOW.min(end - start);
                        let bytes = self.read(serial, start, count as u32)?;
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
                    const EDIT_WINDOW: u64 = layerfs_overlay::READ_WINDOW as u64;
                    while k > 0 && end > start {
                        let from = start.max(end.saturating_sub(EDIT_WINDOW));
                        let bytes = self.read(serial, from, (end - from) as u32)?;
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
