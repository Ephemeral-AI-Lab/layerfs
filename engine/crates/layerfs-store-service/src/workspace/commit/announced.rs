//! What the walk before a merged install found, for the notifications after
//! it: both compare the same two saved roots, so the second would read again
//! every folder the first has just read.
use super::merge::Stale;
use std::{io, sync::Arc};

/// Bytes of names one Commit keeps between the two, at most. A merge that
/// changes more keeps none, and the names are walked again after the install.
const NAMES_BYTES: usize = 1024 * 1024;

/// The names two roots bind differently, folder by folder: a zero and the
/// folder's serial, then each name's length, `before`/`after` serials and bytes.
#[derive(Debug, Default)]
pub(super) struct Names {
    bytes: Vec<u8>,
    folder: Option<u64>,
    past: bool,
}
impl Names {
    pub fn push(&mut self, folder: u64, name: &[u8], before: Option<u64>, after: Option<u64>) {
        let Ok(length @ 1..) = u8::try_from(name.len()) else {
            self.past = true;
            return;
        };
        if self.past || self.bytes.len() + 27 + name.len() > NAMES_BYTES {
            (self.bytes, self.past) = (Vec::new(), true);
            return;
        }
        if self.folder.replace(folder) != Some(folder) {
            self.bytes.push(0);
            self.bytes.extend_from_slice(&folder.to_le_bytes());
        }
        self.bytes.push(length);
        self.bytes
            .extend_from_slice(&before.unwrap_or(0).to_le_bytes());
        self.bytes
            .extend_from_slice(&after.unwrap_or(0).to_le_bytes());
        self.bytes
            .push(u8::from(before.is_some()) | (u8::from(after.is_some()) << 1));
        self.bytes.extend_from_slice(name);
    }
    /// `None` when there were more than one Commit keeps.
    pub fn whole(self) -> Option<Self> {
        (!self.past).then_some(self)
    }
    fn visit(
        &self,
        mut each: impl FnMut(u64, &str, Option<u64>, Option<u64>) -> io::Result<()>,
    ) -> io::Result<()> {
        let (mut rest, mut folder) = (&self.bytes[..], 0);
        while let Some((length, after_len)) = rest.split_first() {
            if *length == 0 {
                let (serial, tail) = after_len
                    .split_first_chunk()
                    .ok_or(io::ErrorKind::InvalidData)?;
                (folder, rest) = (u64::from_le_bytes(*serial), tail);
                continue;
            }
            let (before_b, tail) = after_len
                .split_first_chunk::<8>()
                .ok_or(io::ErrorKind::InvalidData)?;
            let (after_b, tail) = tail
                .split_first_chunk::<8>()
                .ok_or(io::ErrorKind::InvalidData)?;
            let (flags, tail) = tail.split_first().ok_or(io::ErrorKind::InvalidData)?;
            let (name, tail) = tail.split_at(usize::from(*length));
            let before = ((*flags & 1) != 0).then(|| u64::from_le_bytes(*before_b));
            let after = ((*flags & 2) != 0).then(|| u64::from_le_bytes(*after_b));
            each(
                folder,
                std::str::from_utf8(name).map_err(io::Error::other)?,
                before,
                after,
            )?;
            rest = tail;
        }
        Ok(())
    }
}

/// What a merged install made stale, as
/// [`stale_after_install`](crate::store::BoundWorkspace::stale_after_install)
/// reads it from the two roots, without the names of replaced files: the
/// kernel looks those up by itself.
#[derive(Debug)]
pub struct Announced {
    /// The changed serials; of them, those only the merged root has, and those
    /// it no longer has. All sorted.
    pub(super) serials: Arc<[u64]>,
    pub(super) added: Vec<u64>,
    pub(super) removed: Vec<u64>,
    pub(super) names: Names,
}
impl Announced {
    /// Visits every changed child `Entry` name BEFORE any parent `Inode` or
    /// `Removed` invalidation, preventing stale dentry lookups against kept
    /// directory caches.
    pub fn stale(&self, mut visit: impl FnMut(Stale<'_>) -> io::Result<()>) -> io::Result<()> {
        self.names.visit(|parent, name, before, after| {
            visit(Stale::Entry {
                parent,
                name,
                before,
                after,
            })
        })?;
        let (mut ri, mut ai) = (0usize, 0usize);
        for serial in self.serials.iter().copied() {
            while self.removed.get(ri).is_some_and(|&r| r < serial) {
                ri += 1;
            }
            if self.removed.get(ri) == Some(&serial) {
                visit(Stale::Removed(serial))?;
                continue;
            }
            while self.added.get(ai).is_some_and(|&a| a < serial) {
                ai += 1;
            }
            if self.added.get(ai) != Some(&serial) {
                visit(Stale::Inode(serial))?;
            }
        }
        Ok(())
    }
}
