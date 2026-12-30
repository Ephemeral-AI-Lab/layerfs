//! A source inode's carrier assignments, private to one merge attempt.
use std::borrow::Cow;

use super::spill::{keyed, single, Spill, ASSIGNED};
use crate::compare::tree::same_value;
use crate::error::{ContentError, ContentResult};
use crate::object::inode_leaf::{
    decode_inode_value, encode_inode_value, InodeValue, INODE_VALUE_BYTES,
};

const WIDTH: usize = 8 + INODE_VALUE_BYTES;
const FULL: usize = (64 * 1024 / WIDTH) * WIDTH;
// The promoted source point remembers whether any carrier is the source.
const INDEX: &[u8] = b"index";
const GIVEN: &[u8] = b"given";

fn malformed() -> ContentError {
    ContentError::InvalidRecord("merge assignment")
}

fn entry(bytes: &[u8]) -> ContentResult<(u64, InodeValue)> {
    if bytes.len() != WIDTH {
        return Err(malformed());
    }
    let serial = u64::from_be_bytes(bytes[..8].try_into().expect("eight bytes"));
    Ok((serial, decode_inode_value(&bytes[8..])?))
}

/// Match same_value by normalizing the link count. A tag distinguishes
/// value keys from the source point. Verify the full value on every hit.
fn key(source: u64, value: InodeValue) -> [u8; 32] {
    let normalized = InodeValue {
        namespace_ref_count: 1,
        ..value
    };
    let mut key = keyed(source, &encode_inode_value(normalized));
    key[8] |= 0x80;
    key
}

/// Where a new value goes if no previous assignment matches.
#[derive(Default)]
pub(super) enum Slot {
    #[default]
    First,
    Append(Vec<u8>),
    Promote(Vec<u8>),
    Indexed {
        key: [u8; 32],
        given: bool,
    },
}

pub(super) enum Query<'a> {
    Source,
    Value(&'a InodeValue, &'a mut Slot),
}

/// Check every entry of a packed point, even after a match. A promoted
/// point needs only its header and, for a value query, one exact lookup.
pub(super) fn find(spill: &Spill<'_>, source: u64, query: Query<'_>) -> ContentResult<Option<u64>> {
    let found = spill.read(ASSIGNED, single(source), |bytes| {
        let backed = matches!(bytes, Cow::Owned(_));
        if backed && (bytes.as_ref() == INDEX || bytes.as_ref() == GIVEN) {
            let given = bytes.as_ref() == GIVEN;
            let Query::Value(want, slot) = query else {
                return Ok(given.then_some(source));
            };
            let key = key(source, *want);
            *slot = Slot::Indexed { key, given };
            return spill.read(ASSIGNED, key, |row| {
                let (serial, value) = entry(&row)?;
                if !same_value(&value, want) {
                    return Err(malformed());
                }
                Ok(serial)
            });
        }
        if backed && bytes.len() > FULL {
            return Err(malformed());
        }
        let mut found = None;
        for row in bytes.chunks(WIDTH) {
            let (serial, value) = entry(row)?;
            if found.is_none() {
                let matches = match &query {
                    Query::Source => serial == source,
                    Query::Value(want, _) => same_value(&value, want),
                };
                if matches {
                    found = Some(serial);
                }
            }
        }
        if let (None, Query::Value(_, slot)) = (found, query) {
            *slot = if backed && bytes.len() == FULL {
                Slot::Promote(bytes.into_owned())
            } else {
                Slot::Append(bytes.into_owned())
            };
        }
        Ok(found)
    })?;
    Ok(found.flatten())
}

impl Slot {
    pub(super) fn first(&self) -> bool {
        matches!(self, Self::First) || matches!(self, Self::Append(old) if old.is_empty())
    }

    pub(super) fn append(
        self,
        spill: &Spill<'_>,
        source: u64,
        value: InodeValue,
        serial: u64,
    ) -> ContentResult<()> {
        let point = single(source);
        let mut bytes = Vec::with_capacity(match &self {
            Self::Append(old) => old.len() + WIDTH,
            _ => WIDTH,
        });
        if let Self::Append(old) = &self {
            bytes.extend_from_slice(old);
        }
        bytes.extend_from_slice(&serial.to_be_bytes());
        bytes.extend_from_slice(&encode_inode_value(value));
        match self {
            Self::First => spill.insert(ASSIGNED, point, bytes),
            Self::Append(old) => spill.replace(ASSIGNED, point, old, bytes),
            Self::Indexed { key, given } => {
                spill.insert(ASSIGNED, key, bytes)?;
                if !given && serial == source {
                    spill.replace(ASSIGNED, point, INDEX.to_vec(), GIVEN.to_vec())?;
                }
                Ok(())
            }
            Self::Promote(old) => {
                // Each distinct value gets one guarded insertion. Publish the
                // header last. A failed write abandons the attempt's scratch.
                let mut given = serial == source;
                for row in old.chunks(WIDTH) {
                    let (held, value) = entry(row)?;
                    given |= held == source;
                    spill.insert(ASSIGNED, key(source, value), row.to_vec())?;
                }
                spill.insert(ASSIGNED, key(source, value), bytes)?;
                let header = if given { GIVEN } else { INDEX };
                spill.replace(ASSIGNED, point, old, header.to_vec())
            }
        }
    }
}
