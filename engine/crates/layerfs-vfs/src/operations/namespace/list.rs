//! Bounded three-way ordered name merge; deletion work advances its resume key.
use crate::{OverlayRead, SourceView, WorkspaceResult};
use layerfs_content::filesystem::limits::MAXIMUM_NAME_BYTES;
use layerfs_content::filesystem::tree::pages::format::{
    DIRECTORY_LEAF_SERIAL_BYTES, NAME_LENGTH_BYTES,
};
use layerfs_content::ContentError;
use layerfs_overlay::{DirectoryEntry, DirectoryEntryWindow, PAGE_ROWS};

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
impl SourceView {
    /// One processing window visits at most64 distinct keys, including whiteouts.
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
        self.list_from_window(parent, after, local)
    }
    /// Compose an already completed local owner page with its immutable base.
    /// This performs provider demand only; callers admit that capacity before
    /// calling it and retain the original source/completion through consumption.
    pub fn list_from_window(
        &self,
        parent: u64,
        after: Option<&[u8]>,
        local: DirectoryEntryWindow,
    ) -> WorkspaceResult<ViewListing> {
        self.list_from_window_limited(parent, after, local, PAGE_ROWS)
    }
    pub(crate) fn list_from_window_limited(
        &self,
        parent: u64,
        after: Option<&[u8]>,
        local: DirectoryEntryWindow,
        max_entries: usize,
    ) -> WorkspaceResult<ViewListing> {
        if after.is_some_and(|key| key.len() > 255) {
            return Err(ContentError::PathLimitExceeded.into());
        }
        if local.source != self.source || local.parent != parent {
            return Err(ContentError::InvalidRecord("source name response").into());
        }
        let max_entries = max_entries.clamp(1, PAGE_ROWS);
        let base_rows = if local.active.is_empty() && local.captured.is_empty() {
            max_entries
        } else {
            PAGE_ROWS
        };
        let base = if self.inherits(parent, local.parent_inode.as_ref())? {
            self.base
                .list_after_bytes(parent, after, base_rows, PAGE_BYTES)?
        } else {
            layerfs_content::filesystem::DirectoryListing {
                entries: Vec::new(),
                continuation: None,
            }
        };
        for rows in [&local.active, &local.captured] {
            if rows.len() > PAGE_ROWS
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
        let mut b = 0;
        let mut a = 0;
        let mut c = 0;
        let mut entries = Vec::new();
        let mut visited = 0;
        let mut last = None;
        while visited < PAGE_ROWS && entries.len() < max_entries {
            // A base page that ended with a continuation says nothing about
            // the names after its last one: a local key past it would skip
            // the base names between. The window stops at that last name,
            // and the next window resumes after it.
            if b == base.entries.len() && base.continuation.is_some() {
                break;
            }
            let key = [
                base.entries.get(b).map(|(name, _)| name.as_bytes()),
                local.active.get(a).map(|row| row.name.as_slice()),
                local.captured.get(c).map(|row| row.name.as_slice()),
            ]
            .into_iter()
            .flatten()
            .min();
            let Some(key) = key else {
                break;
            };
            let mut serial = None;
            if base
                .entries
                .get(b)
                .is_some_and(|(name, _)| name.as_bytes() == key)
            {
                serial = Some(base.entries[b].1);
                b += 1;
            }
            if let Some(row) = matching(&local.captured, c, key) {
                serial = row.serial;
                c += 1;
            }
            if let Some(row) = matching(&local.active, a, key) {
                serial = row.serial;
                a += 1;
            }
            let key = key.to_vec();
            visited += 1;
            if let Some(serial) = serial {
                entries.push((key.clone(), serial));
            }
            last = Some(key);
        }
        let more = b < base.entries.len()
            || a < local.active.len()
            || c < local.captured.len()
            || base.continuation.is_some()
            || local.active.len() == PAGE_ROWS
            || local.captured.len() == PAGE_ROWS;
        Ok(ViewListing {
            entries,
            continuation: if more { last } else { None },
            visited,
        })
    }
}
fn matching<'a>(
    rows: &'a [DirectoryEntry],
    index: usize,
    key: &[u8],
) -> Option<&'a DirectoryEntry> {
    rows.get(index).filter(|row| row.name == key)
}
