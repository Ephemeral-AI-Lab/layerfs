//! Bounded three-way ordered name merge; deletion work advances its resume key.
use crate::{OverlayRead, SourceView, WorkspaceResult};
use layerfs_content::filesystem::limits::MAXIMUM_NAME_BYTES;
use layerfs_content::filesystem::tree::pages::format::{
    DIRECTORY_LEAF_SERIAL_BYTES, NAME_LENGTH_BYTES,
};
use layerfs_content::filesystem::{DirectoryListing, NameBytes};
use layerfs_content::ContentError;
use layerfs_overlay::{DirectoryEntryWindow, PAGE_ROWS};
use std::cmp::Ordering;

/// The bytes one base page may spend: what the directory reader charges a
/// row of the longest name, `PAGE_ROWS` times, so a page of any names holds
/// `PAGE_ROWS` rows and ends on its row bound rather than its byte bound.
const PAGE_BYTES: usize =
    PAGE_ROWS * (NAME_LENGTH_BYTES + DIRECTORY_LEAF_SERIAL_BYTES + MAXIMUM_NAME_BYTES);
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewListing {
    pub entries: Vec<(Vec<u8>, u64)>,
    pub continuation: Option<Vec<u8>>,
    pub visited: usize,
}
/// What one window lists, for a caller of this crate: a short name is held in
/// place, where [`ViewListing`] gives each a vector.
pub(crate) struct ListedNames {
    pub(crate) entries: Vec<(NameBytes, u64)>,
    pub(crate) continuation: Option<Vec<u8>>,
    pub(crate) visited: usize,
}
impl SourceView {
    /// One processing window visits at most `local.rows` distinct keys,
    /// including whiteouts.
    /// Empty output may have continuation. The resume key is the last visited
    /// name, so a name bound for the whole enumeration is returned exactly once
    /// and names created, removed or renamed meanwhile may or may not appear.
    /// A directory created above the installed floor makes no base demand.
    pub fn list(
        &self,
        overlay: &impl OverlayRead,
        parent: u64,
        after: Option<&[u8]>,
    ) -> WorkspaceResult<ViewListing> {
        if after.is_some_and(|key| key.len() > 255) {
            return Err(ContentError::PathLimitExceeded.into());
        }
        let local = overlay.directory_entries(self.source, parent, after)?;
        let listed = self.list_from_window(parent, after, &local)?;
        let names = listed.entries.into_iter();
        Ok(ViewListing {
            entries: names
                .map(|(name, serial)| (name.to_vec(), serial))
                .collect(),
            continuation: listed.continuation,
            visited: listed.visited,
        })
    }
    /// Compose an already completed local owner page with its immutable base.
    /// This performs provider demand only; callers admit that capacity before
    /// calling it and retain the original source/completion through consumption.
    pub(crate) fn list_from_window(
        &self,
        parent: u64,
        after: Option<&[u8]>,
        local: &DirectoryEntryWindow,
    ) -> WorkspaceResult<ListedNames> {
        if after.is_some_and(|key| key.len() > 255) {
            return Err(ContentError::PathLimitExceeded.into());
        }
        if local.source != self.source || local.parent != parent {
            return Err(ContentError::InvalidRecord("source name response").into());
        }
        let base = if self.inherits(parent, local.parent_inode.as_ref())? {
            self.base
                .list_after_bytes(parent, after, local.rows, PAGE_BYTES)?
        } else {
            DirectoryListing {
                entries: Vec::new(),
                continuation: None,
            }
        };
        for rows in [&local.active, &local.captured] {
            if rows.len() > local.rows
                || rows.windows(2).any(|p| p[0].name >= p[1].name)
                || rows.iter().any(|row| {
                    row.parent != parent
                        || row.name.is_empty()
                        || row.name.len() > 255
                        || after.is_some_and(|key| row.name.as_slice() <= key)
                })
            {
                return Err(ContentError::InvalidRecord("source name window").into());
            }
        }
        // A base name moves from its page into the listing.
        let DirectoryListing {
            entries: base,
            continuation,
        } = base;
        let mut entries: Vec<(NameBytes, u64)> =
            Vec::with_capacity(base.len() + local.active.len());
        let mut base = base.into_iter().peekable();
        let mut active = local.active.iter().peekable();
        let mut captured = local.captured.iter().peekable();
        let mut visited = 0;
        // The last visited name, when it is not the last listed one.
        let mut removed = None;
        while visited < local.rows {
            let inherited = base.peek().map(|(name, _)| name.as_bytes());
            // A base page that ended with a continuation says nothing about
            // the names after its last one: a local key past it would skip
            // the base names between. The window stops at that last name,
            // and the next window resumes after it.
            if inherited.is_none() && continuation.is_some() {
                break;
            }
            // The next local name's latest row: an active one hides a captured.
            let row = match (active.peek(), captured.peek()) {
                (Some(active), Some(captured)) if captured.name < active.name => Some(*captured),
                (Some(active), _) => Some(*active),
                (None, captured) => captured.copied(),
            };
            let order = match (inherited, row) {
                (None, None) => break,
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(name), Some(row)) => name.cmp(row.name.as_slice()),
            };
            visited += 1;
            let inherited = base.next_if(|_| order.is_le());
            if let Some(row) = row.filter(|_| order.is_ge()) {
                active.next_if(|next| next.name == row.name);
                captured.next_if(|next| next.name == row.name);
                match row.serial {
                    Some(serial) => entries.push((row.name.as_slice().into(), serial)),
                    None => {
                        removed = Some(&row.name);
                        continue;
                    }
                }
            } else if let Some((name, serial)) = inherited {
                entries.push((name.into_bytes(), serial));
            }
            removed = None;
        }
        let more = base.peek().is_some()
            || active.peek().is_some()
            || captured.peek().is_some()
            || continuation.is_some()
            || local.active.len() == local.rows
            || local.captured.len() == local.rows;
        let listed = || entries.last().map(|(name, _)| name.as_slice());
        let last = removed.map(Vec::as_slice).or_else(listed);
        let continuation = last.filter(|_| more).map(<[u8]>::to_vec);
        Ok(ListedNames {
            entries,
            continuation,
            visited,
        })
    }
}
