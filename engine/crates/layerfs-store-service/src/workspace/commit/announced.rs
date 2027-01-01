//! What the walk before a merged install found, for the notifications after
//! it: both compare the same two saved roots, so the second would read again
//! every folder the first has just read.
use super::merge::Stale;
use std::{io, sync::Arc};

/// Bytes of names one Commit keeps between the two, at most. A merge that
/// changes more keeps none, and the names are walked again after the install.
const NAMES_BYTES: usize = 1024 * 1024;

/// The names two roots bind differently, folder by folder: a zero and the
/// folder's serial, then each name after its length.
#[derive(Debug, Default)]
pub(super) struct Names {
    bytes: Vec<u8>,
    folder: Option<u64>,
    past: bool,
}
impl Names {
    pub fn push(&mut self, folder: u64, name: &[u8]) {
        let Ok(length @ 1..) = u8::try_from(name.len()) else {
            self.past = true;
            return;
        };
        if self.past || self.bytes.len() + 10 + name.len() > NAMES_BYTES {
            (self.bytes, self.past) = (Vec::new(), true);
            return;
        }
        if self.folder.replace(folder) != Some(folder) {
            self.bytes.push(0);
            self.bytes.extend_from_slice(&folder.to_le_bytes());
        }
        self.bytes.push(length);
        self.bytes.extend_from_slice(name);
    }
    /// `None` when there were more than one Commit keeps.
    pub fn whole(self) -> Option<Self> {
        (!self.past).then_some(self)
    }
    fn visit(&self, mut each: impl FnMut(u64, &str) -> io::Result<()>) -> io::Result<()> {
        let (mut rest, mut folder) = (&self.bytes[..], 0);
        while let Some((length, after)) = rest.split_first() {
            if *length == 0 {
                let (serial, after) = after
                    .split_first_chunk()
                    .ok_or(io::ErrorKind::InvalidData)?;
                (folder, rest) = (u64::from_le_bytes(*serial), after);
                continue;
            }
            let (name, after) = after.split_at(usize::from(*length));
            each(folder, std::str::from_utf8(name).map_err(io::Error::other)?)?;
            rest = after;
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
    /// Visits every inode, then every name.
    pub fn stale(&self, mut visit: impl FnMut(Stale<'_>) -> io::Result<()>) -> io::Result<()> {
        for serial in self.serials.iter().copied() {
            if self.removed.binary_search(&serial).is_ok() {
                visit(Stale::Removed(serial))?;
            } else if self.added.binary_search(&serial).is_err() {
                visit(Stale::Inode(serial))?;
            }
        }
        self.names
            .visit(|parent, name| visit(Stale::Entry { parent, name }))
    }
}
