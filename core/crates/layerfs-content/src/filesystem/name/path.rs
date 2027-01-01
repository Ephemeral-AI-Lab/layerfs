//! Canonical names: byte grammar, ordering and declared bound.
//!
//! A name is one nonempty, at-most-255-byte UTF-8 component without NUL, `/` or
//! `\`, and never `.` or `..`. Ordering is byte order, which is what the sorted
//! tree engine requires and what the reference uses.

use std::cmp::Ordering;

use super::bytes::NameBytes;
use crate::error::{ContentError, ContentResult};
use crate::filesystem::limits::MAXIMUM_NAME_BYTES;

/// One checked path component.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct PathName {
    bytes: NameBytes,
}

impl PathName {
    /// Checks and owns one name.
    pub fn new(value: &str) -> ContentResult<Self> {
        Self::from_bytes(value.as_bytes())
    }

    /// Checks and owns one raw name.
    pub fn from_bytes(bytes: &[u8]) -> ContentResult<Self> {
        validate_name(bytes)?;
        Ok(Self {
            bytes: bytes.into(),
        })
    }

    /// Raw bytes of the name.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The raw bytes, given up by the name.
    pub fn into_bytes(self) -> NameBytes {
        self.bytes
    }

    /// The name as text; construction proved it is UTF-8.
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes).map_or("", |value| value)
    }
}

impl Ord for PathName {
    fn cmp(&self, other: &Self) -> Ordering {
        self.bytes.cmp(&other.bytes)
    }
}

impl PartialOrd for PathName {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl TryFrom<&str> for PathName {
    type Error = ContentError;

    fn try_from(value: &str) -> ContentResult<Self> {
        Self::new(value)
    }
}

fn validate_name(bytes: &[u8]) -> ContentResult<()> {
    if bytes.is_empty() {
        return Err(ContentError::InvalidPath);
    }
    if bytes.len() > MAXIMUM_NAME_BYTES {
        return Err(ContentError::PathLimitExceeded);
    }
    // One pass over a short name; only one with a byte past ASCII is decoded.
    let (refused, high) = bytes.iter().fold((false, 0_u8), |(refused, high), byte| {
        (refused | matches!(byte, 0 | b'/' | b'\\'), high | byte)
    });
    if !high.is_ascii() && std::str::from_utf8(bytes).is_err() {
        return Err(ContentError::InvalidUtf8);
    }
    if refused || bytes == b"." || bytes == b".." {
        return Err(ContentError::InvalidPath);
    }
    Ok(())
}
