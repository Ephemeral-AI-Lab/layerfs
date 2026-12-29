//! Ordered assignments for one source inode, in merge scratch only.
use std::borrow::Cow;

use super::spill::{pair, Spill, ASSIGNED};
use crate::error::{ContentError, ContentResult};
use crate::object::inode_leaf::{
    decode_inode_value, encode_inode_value, InodeValue, INODE_VALUE_BYTES,
};

const WIDTH: usize = 8 + INODE_VALUE_BYTES;
const FULL: usize = (64 * 1024 / WIDTH) * WIDTH;
const MORE: &[u8] = b"next";
const _: () = assert!(FULL + MORE.len() <= 64 * 1024);

/// A miss keeps just the last point for its guarded replacement.
#[derive(Default)]
pub(super) struct Tail {
    part: u64,
    old: Option<Vec<u8>>,
    split: bool,
}

fn malformed() -> ContentError {
    ContentError::InvalidRecord("merge assignment")
}

/// Even after a match, check every subsequent entry and promised continuation.
/// A full, unmarked point ends the search without an extra backing read.
pub(super) fn find(
    spill: &Spill<'_>,
    source: u64,
    matches: impl Fn(&InodeValue, u64) -> bool,
    mut tail: Option<&mut Tail>,
) -> ContentResult<Option<u64>> {
    let mut found = None;
    let mut part = 0_u64;
    loop {
        let more = spill.read(ASSIGNED, pair(source, part), |bytes| {
            // Taking a run chunk can free held space between two assignments.
            // Once a chain starts, keep its point size independent of placement.
            let bounded = part != 0 || matches!(bytes, Cow::Owned(_));
            let continued = bounded && bytes.len() == FULL + MORE.len() && bytes.ends_with(MORE);
            let entries = if continued { &bytes[..FULL] } else { &bytes };
            if (part != 0 && entries.is_empty()) || (bounded && entries.len() > FULL) {
                return Err(malformed());
            }
            for chunk in entries.chunks(WIDTH) {
                if chunk.len() != WIDTH {
                    return Err(malformed());
                }
                let serial = u64::from_be_bytes(chunk[..8].try_into().expect("eight bytes"));
                let value = decode_inode_value(&chunk[8..])?;
                if found.is_none() && matches(&value, serial) {
                    found = Some(serial);
                }
            }
            if !continued && found.is_none() {
                if let Some(tail) = tail.take() {
                    tail.part = part;
                    tail.split = bounded && bytes.len() == FULL;
                    tail.old = Some(bytes.into_owned());
                }
            }
            Ok(continued)
        })?;
        match more {
            Some(true) => part = part.checked_add(1).ok_or_else(malformed)?,
            None if part != 0 => return Err(malformed()),
            _ => return Ok(found),
        }
    }
}

impl Tail {
    pub(super) fn first(&self) -> bool {
        self.old.as_ref().is_none_or(Vec::is_empty)
    }

    /// Leave a held first point in place. Backing batches allow at most 64 KiB.
    /// On overflow, mark the full point and start another in a separate batch.
    /// A failed write abandons this merge's scratch, with no retry.
    pub(super) fn append(
        mut self,
        spill: &Spill<'_>,
        source: u64,
        value: InodeValue,
        serial: u64,
    ) -> ContentResult<()> {
        if let Some(old) = self.old.take_if(|_| self.split) {
            let continued = [old.as_slice(), MORE].concat();
            spill.replace(ASSIGNED, pair(source, self.part), old, continued)?;
            self.part = self.part.checked_add(1).ok_or_else(malformed)?;
        }
        let key = pair(source, self.part);
        let old = self.old.as_deref().unwrap_or_default();
        let mut bytes = Vec::with_capacity(old.len() + WIDTH);
        bytes.extend_from_slice(old);
        bytes.extend_from_slice(&serial.to_be_bytes());
        bytes.extend_from_slice(&encode_inode_value(value));
        match self.old {
            None => spill.insert(ASSIGNED, key, bytes),
            Some(old) => spill.replace(ASSIGNED, key, old, bytes),
        }
    }
}
