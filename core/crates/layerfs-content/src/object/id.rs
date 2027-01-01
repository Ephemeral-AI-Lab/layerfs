//! Canonical object identity: a fixed 32-byte digest over frozen framing.
//!
//! Identity is a BLAKE3 digest of a frozen domain separator followed by the
//! canonical object bytes, so it is not a raw content digest of the payload and
//! identical canonical bytes always produce the same ID.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::{self, Write};
use std::hash::{BuildHasherDefault, Hasher};
use std::str::FromStr;

use crate::error::{ContentError, ContentResult};

/// Width of a canonical object identity in bytes.
pub const DIGEST_BYTES: usize = 32;

/// Frozen domain separator for v2 object identity.
pub const OBJECT_DOMAIN: &[u8] = b"layerfs/object/v2\0";

/// Bytes hashed as one run: sixteen BLAKE3 chunks.
const HEAD_BYTES: usize = 16 * 1024;
/// Objects this small are hashed after the separator as they are: at most
/// two chunks gain nothing from a joined head.
const SPLIT_BELOW: usize = 2 * 1024;

/// Immutable canonical object identity.
#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub struct ObjectId([u8; DIGEST_BYTES]);

impl Ord for ObjectId {
    /// The order of the identity's bytes. The first eight nearly always decide
    /// between two digests: compared in place, as one number, where byte slices
    /// call `memcmp` for every step through an ordered map.
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.head()
            .cmp(&other.head())
            .then_with(|| self.0.cmp(&other.0))
    }
}

impl PartialOrd for ObjectId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl ObjectId {
    /// The first eight bytes as a number, the first one the most significant.
    #[inline]
    fn head(&self) -> u64 {
        let mut head = [0; 8];
        head.copy_from_slice(&self.0[..8]);
        u64::from_be_bytes(head)
    }

    /// Identity of `canonical` under the frozen object domain.
    pub fn for_bytes(canonical: &[u8]) -> Self {
        if canonical.len() > SPLIT_BELOW {
            return Self::aligned(canonical);
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update(OBJECT_DOMAIN);
        hasher.update(canonical);
        Self(*hasher.finalize().as_bytes())
    }

    /// Identity of an object whose canonical bytes follow [`OBJECT_DOMAIN`] in
    /// `separated`, as [`crate::payload_front`] begins them.
    pub fn for_separated(separated: &[u8]) -> Self {
        Self(*blake3::hash(separated).as_bytes())
    }

    /// The same digest with the chunks of the hash laid out for its widest
    /// path. BLAKE3 hashes up to sixteen 1 KiB chunks at once, but only from
    /// one contiguous, aligned run: after the short separator alone, every
    /// chunk of an object straddles that alignment and most are hashed one,
    /// two or four at a time. So the separator and the object's head are
    /// joined on the stack, one full run, and the rest follows aligned,
    /// hashed where it is. Nothing is kept after the call.
    fn aligned(canonical: &[u8]) -> Self {
        let (head, rest) =
            canonical.split_at(canonical.len().min(HEAD_BYTES - OBJECT_DOMAIN.len()));
        let mut joined = [0_u8; HEAD_BYTES];
        let joined = &mut joined[..OBJECT_DOMAIN.len() + head.len()];
        joined[..OBJECT_DOMAIN.len()].copy_from_slice(OBJECT_DOMAIN);
        joined[OBJECT_DOMAIN.len()..].copy_from_slice(head);
        if rest.is_empty() {
            return Self(*blake3::hash(joined).as_bytes());
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update(joined);
        hasher.update(rest);
        Self(*hasher.finalize().as_bytes())
    }

    /// Starts the identity of canonical bytes that arrive in parts over time.
    pub fn stream() -> IdentityStream {
        let mut hasher = blake3::Hasher::new();
        hasher.update(OBJECT_DOMAIN);
        IdentityStream(hasher)
    }

    /// Rebuilds an identity from its fixed-width representation.
    pub fn from_bytes(bytes: &[u8]) -> ContentResult<Self> {
        let digest: [u8; DIGEST_BYTES] =
            bytes
                .try_into()
                .map_err(|_| ContentError::InvalidIdentityLength {
                    expected: DIGEST_BYTES,
                    actual: bytes.len(),
                })?;
        Ok(Self(digest))
    }

    /// Borrows the fixed-width representation.
    pub const fn as_bytes(&self) -> &[u8; DIGEST_BYTES] {
        &self.0
    }

    /// Copies the fixed-width representation.
    pub const fn to_bytes(self) -> [u8; DIGEST_BYTES] {
        self.0
    }
}

/// Entries by object identity.
pub type IdentityMap<V> = HashMap<ObjectId, V, BuildHasherDefault<IdentityHasher>>;

/// An object identity is a hash of its object: its first bytes place it.
#[derive(Default)]
pub struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        if let Some(head) = bytes.first_chunk() {
            self.0 = u64::from_le_bytes(*head);
        }
    }
    /// The identity's length, the same for every one.
    fn write_usize(&mut self, _: usize) {}
}

/// The identity of canonical bytes supplied in order, part by part: what
/// `ObjectId::for_bytes` gives their concatenation. Fixed in size; it keeps
/// no byte it was given.
#[derive(Clone, Debug)]
pub struct IdentityStream(blake3::Hasher);

impl IdentityStream {
    /// Adds the next canonical bytes.
    pub fn update(&mut self, part: &[u8]) {
        self.0.update(part);
    }

    /// Identity of every byte added so far.
    pub fn finish(&self) -> ObjectId {
        ObjectId(*self.0.finalize().as_bytes())
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("ObjectId")
            .field(&self.to_string())
            .finish()
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for byte in self.0 {
            formatter.write_char(char::from(HEX[usize::from(byte >> 4)]))?;
            formatter.write_char(char::from(HEX[usize::from(byte & 0x0f)]))?;
        }
        Ok(())
    }
}

impl FromStr for ObjectId {
    type Err = ContentError;

    fn from_str(value: &str) -> ContentResult<Self> {
        if value.len() != DIGEST_BYTES * 2 {
            return Err(ContentError::InvalidIdentityText);
        }
        let mut bytes = [0_u8; DIGEST_BYTES];
        for (index, pair) in value.as_bytes().chunks_exact(2).enumerate() {
            bytes[index] = (hex(pair[0])? << 4) | hex(pair[1])?;
        }
        Ok(Self(bytes))
    }
}

fn hex(value: u8) -> ContentResult<u8> {
    match value {
        b'0'..=b'9' => Ok(value - b'0'),
        b'a'..=b'f' => Ok(value - b'a' + 10),
        b'A'..=b'F' => Ok(value - b'A' + 10),
        _ => Err(ContentError::InvalidIdentityText),
    }
}
