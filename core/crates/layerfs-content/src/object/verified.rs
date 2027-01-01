//! Canonical bytes together with the identity they were hashed to.
//!
//! An object is authenticated once, where its bytes are rebuilt or arrive
//! from a Store. [`VerifiedObject`] carries that answer on: its identity is
//! computed from the bytes it keeps, by its own constructors and nowhere
//! else, and nothing reaches those bytes to change them afterwards. So
//! comparing [`VerifiedObject::id`] with an expected identity answers what
//! hashing the bytes a second time would.

use crate::error::{ContentError, ContentResult};
use crate::object::ObjectId;
use crate::policy::MAX_CANONICAL_OBJECT_BYTES;

/// Canonical bytes and the identity they hash to.
///
/// [`Self::hash`] and [`Self::verify`] hash the bytes they keep;
/// [`Self::scanned`] wraps a whole-file payload already hashed to `id` by
/// `layerfs-storage`'s scan window under the canonical prefix. The bytes are
/// handed out read-only or moved out whole, so the identity stays the hash of
/// exactly these bytes for the object's life.
#[derive(Clone, Debug)]
pub struct VerifiedObject {
    id: ObjectId,
    bytes: Vec<u8>,
}

impl VerifiedObject {
    /// `bytes` and the identity they hash to ([`ObjectId::for_bytes`]).
    pub fn hash(bytes: Vec<u8>) -> Self {
        Self {
            id: ObjectId::for_bytes(&bytes),
            bytes,
        }
    }

    /// The whole file `id` with these bytes, which a scan window has hashed to
    /// `id` already, in one piece with what its identity covers before them.
    pub fn scanned(id: ObjectId, payload: &[u8]) -> ContentResult<Self> {
        let (front, _) = crate::payload_front(payload.len(), false)?;
        let head = &front[front.len() - crate::policy::WHOLE_FILE_CANONICAL_OVERHEAD..];
        let total = head
            .len()
            .checked_add(payload.len())
            .ok_or(ContentError::LengthOverflow)?;
        if total > MAX_CANONICAL_OBJECT_BYTES {
            return Err(ContentError::ObjectLimitExceeded {
                limit: MAX_CANONICAL_OBJECT_BYTES,
                actual: total,
            });
        }
        let mut bytes = Vec::with_capacity(total);
        bytes.extend_from_slice(head);
        bytes.extend_from_slice(payload);
        Ok(Self { id, bytes })
    }

    /// `bytes` as the object `expected`, when they are no larger than a
    /// canonical object may be and hash to `expected`; else
    /// [`ContentError::ObjectLimitExceeded`] or
    /// [`ContentError::IdentityMismatch`]. The ceiling is checked first, so
    /// oversized bytes are refused without being hashed.
    pub fn verify(expected: ObjectId, bytes: Vec<u8>) -> ContentResult<Self> {
        if bytes.len() > MAX_CANONICAL_OBJECT_BYTES {
            return Err(ContentError::ObjectLimitExceeded {
                limit: MAX_CANONICAL_OBJECT_BYTES,
                actual: bytes.len(),
            });
        }
        let object = Self::hash(bytes);
        if object.id != expected {
            return Err(ContentError::IdentityMismatch);
        }
        Ok(object)
    }

    /// The identity of the canonical bytes.
    pub const fn id(&self) -> ObjectId {
        self.id
    }

    /// The canonical bytes, including the envelope.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Canonical length in bytes.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Whether the canonical bytes are empty.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Moves the canonical bytes out.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}
