//! Versioned raw meanings under the filesystem operation marker.
use crate::filesystem::construction::reference_count::meaning::derived_count;
use crate::filesystem::name::path::PathName;
use crate::object::inode_leaf::{
    decode_inode_value, encode_inode_value, InodeValue, INODE_VALUE_BYTES,
};
use crate::{ContentError, ContentResult, ObjectId};
use crate::{EditRecordChange, EditRecordExpected, EditRecordKey};

pub(super) const ROW: u32 = 0x4653_0005;
pub(super) const WORK: u32 = ROW + 2;
pub(super) const FRAME: u32 = ROW + 3;
pub(super) const NODE: u32 = ROW + 4;

pub(super) fn key(kind: u32, serial: u64) -> EditRecordKey {
    let mut key = [0; 32];
    key[24..].copy_from_slice(&serial.to_be_bytes());
    EditRecordKey { kind, key }
}
pub(super) fn serial(key: [u8; 32]) -> ContentResult<u64> {
    if key[..24].iter().any(|byte| *byte != 0) {
        return Err(ContentError::InvalidRecord("filesystem reference key"));
    }
    let serial = u64::from_be_bytes(
        key[24..]
            .try_into()
            .map_err(|_| ContentError::UnexpectedEof)?,
    );
    if serial == 0 {
        return Err(ContentError::InvalidRecord("filesystem reference key"));
    }
    Ok(serial)
}
pub(super) fn change(
    kind: u32,
    serial: u64,
    old: Option<Vec<u8>>,
    value: Option<Vec<u8>>,
) -> EditRecordChange {
    EditRecordChange {
        key: key(kind, serial),
        expected: old.map_or(EditRecordExpected::Missing, EditRecordExpected::ExactBytes),
        value,
    }
}

/// The bindings one inode gained and lost in this operation, as the pages of
/// its directories reported them.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Tally {
    pub gained: u64,
    pub lost: u64,
}
impl Tally {
    pub fn encode(self) -> Vec<u8> {
        match (self.gained, self.lost) {
            (1, 0) => return vec![2],
            (0, 1) => return vec![3],
            _ => {}
        }
        let mut bytes = Vec::with_capacity(17);
        bytes.push(1);
        bytes.extend_from_slice(&self.gained.to_be_bytes());
        bytes.extend_from_slice(&self.lost.to_be_bytes());
        bytes
    }
    pub fn decode(bytes: &[u8]) -> ContentResult<Self> {
        match bytes {
            [2] => Ok(Self { gained: 1, lost: 0 }),
            [3] => Ok(Self { gained: 0, lost: 1 }),
            [1, sums @ ..] if sums.len() == 16 => Ok(Self {
                gained: u64::from_be_bytes(sums[..8].try_into().unwrap()),
                lost: u64::from_be_bytes(sums[8..].try_into().unwrap()),
            }),
            _ => Err(ContentError::InvalidRecord("filesystem reference row")),
        }
    }
    pub fn plus(self, other: Self) -> ContentResult<Self> {
        let sum = |a: u64, b: u64| a.checked_add(b).ok_or(ContentError::LengthOverflow);
        Ok(Self {
            gained: sum(self.gained, other.gained)?,
            lost: sum(self.lost, other.lost)?,
        })
    }
    /// The signed effect on an existing inode's count.
    pub fn delta(self) -> ContentResult<i64> {
        i64::try_from(i128::from(self.gained) - i128::from(self.lost))
            .map_err(|_| ContentError::LengthOverflow)
    }
    /// The bindings of an inode its base gave `base` of them.
    pub fn count(self, base: u64) -> ContentResult<u64> {
        derived_count(base, self.delta()?)
    }
}

pub(super) struct Item {
    pub serial: u64,
    pub base: Option<InodeValue>,
}
impl Item {
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(10 + self.base.map_or(0, |_| INODE_VALUE_BYTES));
        bytes.push(1);
        bytes.extend_from_slice(&self.serial.to_be_bytes());
        bytes.push(u8::from(self.base.is_some()));
        if let Some(base) = self.base {
            bytes.extend_from_slice(&encode_inode_value(base));
        }
        bytes
    }
    pub fn decode(bytes: &[u8]) -> ContentResult<Self> {
        if bytes.len() < 10 || bytes[0] != 1 {
            return Err(ContentError::InvalidRecord("filesystem release work"));
        }
        let serial = u64::from_be_bytes(
            bytes[1..9]
                .try_into()
                .map_err(|_| ContentError::UnexpectedEof)?,
        );
        if serial == 0 {
            return Err(ContentError::InvalidRecord("filesystem release work"));
        }
        let base = match bytes[9] {
            0 if bytes.len() == 10 => None,
            1 if bytes.len() == 10 + INODE_VALUE_BYTES => Some(decode_inode_value(
                bytes[10..]
                    .try_into()
                    .map_err(|_| ContentError::UnexpectedEof)?,
            )?),
            _ => return Err(ContentError::InvalidRecord("filesystem release work")),
        };
        Ok(Self { serial, base })
    }
}

pub(super) struct Frame {
    pub serial: u64,
    pub root: ObjectId,
    pub accepted: bool,
    pub finished: bool,
    pub after: Option<PathName>,
}
impl Frame {
    pub fn encode(&self) -> Vec<u8> {
        let name = self.after.as_ref().map_or(&[][..], PathName::as_bytes);
        let mut bytes = Vec::with_capacity(45 + name.len());
        bytes.push(1);
        bytes.extend_from_slice(&self.serial.to_be_bytes());
        bytes.extend_from_slice(&self.root.to_bytes());
        bytes.extend_from_slice(&[u8::from(self.accepted), u8::from(self.finished)]);
        bytes.extend_from_slice(&(name.len() as u16).to_be_bytes());
        bytes.extend_from_slice(name);
        bytes
    }
    pub fn decode(bytes: &[u8]) -> ContentResult<Self> {
        if bytes.len() < 45 || bytes[0] != 1 || bytes[41] > 1 || bytes[42] > 1 {
            return Err(ContentError::InvalidRecord("filesystem release frame"));
        }
        let serial = u64::from_be_bytes(
            bytes[1..9]
                .try_into()
                .map_err(|_| ContentError::UnexpectedEof)?,
        );
        let len = usize::from(u16::from_be_bytes(
            bytes[43..45]
                .try_into()
                .map_err(|_| ContentError::UnexpectedEof)?,
        ));
        if serial == 0 || len > 255 || bytes.len() != 45 + len {
            return Err(ContentError::InvalidRecord("filesystem release frame"));
        }
        Ok(Self {
            serial,
            root: ObjectId::from_bytes(&bytes[9..41])?,
            accepted: bytes[41] == 1,
            finished: bytes[42] == 1,
            after: if len == 0 {
                None
            } else {
                Some(PathName::from_bytes(&bytes[45..])?)
            },
        })
    }
}
