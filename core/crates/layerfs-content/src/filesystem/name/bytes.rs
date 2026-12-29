//! The bytes of one name, a usual one in place.

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;

/// The longest name held in place: with its length and form it fills what an
/// allocation's pointer, length and capacity do.
const IN_PLACE: usize = 22;

/// The bytes of one name. A name of at most 22 bytes, which most are, needs no
/// allocation of its own, in a decoded page as in a listing.
#[derive(Clone)]
pub struct NameBytes(Form);

#[derive(Clone)]
enum Form {
    /// The first `len` bytes; the rest are zero.
    Place { len: u8, bytes: [u8; IN_PLACE] },
    /// A longer name.
    Apart(Box<[u8]>),
}

impl NameBytes {
    /// The bytes as a slice.
    pub fn as_slice(&self) -> &[u8] {
        match &self.0 {
            Form::Place { len, bytes } => bytes.get(..usize::from(*len)).unwrap_or(bytes),
            Form::Apart(bytes) => bytes,
        }
    }
}

impl From<&[u8]> for NameBytes {
    fn from(name: &[u8]) -> Self {
        let mut bytes = [0; IN_PLACE];
        let Some(place) = bytes.get_mut(..name.len()) else {
            return Self(Form::Apart(name.into()));
        };
        place.copy_from_slice(name);
        let len = name.len() as u8;
        Self(Form::Place { len, bytes })
    }
}

impl Deref for NameBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl AsRef<[u8]> for NameBytes {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl PartialEq<Vec<u8>> for NameBytes {
    fn eq(&self, other: &Vec<u8>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<const N: usize> PartialEq<&[u8; N]> for NameBytes {
    fn eq(&self, other: &&[u8; N]) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl PartialEq for NameBytes {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (
                Form::Place { len, bytes },
                Form::Place {
                    len: size,
                    bytes: with,
                },
            ) => len == size && bytes == with,
            _ => self.as_slice() == other.as_slice(),
        }
    }
}

impl Eq for NameBytes {}

impl Ord for NameBytes {
    /// Byte order. Of two names in place the first byte that differs decides,
    /// a zero past the end of the shorter one included; without one the
    /// longer name is the later.
    fn cmp(&self, other: &Self) -> Ordering {
        match (&self.0, &other.0) {
            (
                Form::Place { len, bytes },
                Form::Place {
                    len: size,
                    bytes: with,
                },
            ) => bytes.cmp(with).then(len.cmp(size)),
            _ => self.as_slice().cmp(other.as_slice()),
        }
    }
}

impl PartialOrd for NameBytes {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Hash for NameBytes {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state);
    }
}

impl fmt::Debug for NameBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_slice().fmt(f)
    }
}
