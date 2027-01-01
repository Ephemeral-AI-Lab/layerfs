//! Sibling walk bookkeeping and bounded small-file batch selection.
use super::streams::{
    Binding, Place, SiblingGroup, Streams, PASSED_FOLDERS, SIBLING_PREFETCH_BYTES,
    SIBLING_SMALL_FILE_MAX_BYTES,
};
use layerfs_content::{policy::WHOLE_FILE_CANONICAL_OVERHEAD, ObjectId};
use std::collections::BTreeSet;

impl Streams {
    /// Whether the next folder's first file tells of a walk: a batch came here
    /// before, or the folder has more than the one file that was read alone. To
    /// read one file of each folder is no walk.
    pub(super) fn walks_on(&self, place: &Place) -> bool {
        let group = self.sibling_groups.get(&place.asked.0);
        place.took > 0 || group.is_some_and(|group| group.entries.len() > 1)
    }
    /// The folders a walk comes through right before `dir`, back to the first
    /// that holds something unread, that one too.
    pub(super) fn passed_to<'a>(
        &'a self,
        mut dir: Binding,
        mut group: &'a SiblingGroup,
    ) -> ([u64; PASSED_FOLDERS], usize) {
        let mut passed = [0_u64; PASSED_FOLDERS];
        let mut len = 0;
        while len < PASSED_FOLDERS {
            let Some(before) = group.before else { break };
            let Some(found) = self.sibling_groups.get(&(dir.0, before)) else {
                break;
            };
            if found.next != Some(dir.1) {
                break;
            }
            passed[len] = before;
            len += 1;
            if found.has_unread() {
                break;
            }
            (dir, group) = ((dir.0, before), found);
        }
        (passed, len)
    }
    /// A read came to a file `batch` had brought.
    pub(super) fn came(&mut self, batch: u32) {
        let place = self.places.iter_mut().find(|place| place.batch == batch);
        if let Some(place) = place.filter(|_| batch != 0) {
            place.read += 1;
        }
    }
    pub(super) fn next_dir(&self, dir: Binding) -> Option<Binding> {
        let next = self.sibling_groups.get(&dir)?.next?;
        Some((dir.0, next))
    }
    /// A walk comes to `next` after `dir`.
    pub(crate) fn follows(&mut self, dir: Binding, next: u64) {
        if let Some(group) = self.sibling_groups.get_mut(&dir) {
            group.next = Some(next);
        }
        if let Some(group) = self.sibling_groups.get_mut(&(dir.0, next)) {
            group.before = Some(dir.1);
        }
    }
}

/// Whether a file of `length` bytes is fetched with others: a small one, which
/// is not empty.
pub(crate) const fn is_small(length: u64) -> bool {
    length != 0 && length <= SIBLING_SMALL_FILE_MAX_BYTES
}

/// The objects one demand fetches for `files`, roots and lengths, the demanded
/// one first: each once, of the others those the cache lacks, at most
/// `max_bytes` and [`SIBLING_PREFETCH_BYTES`].
pub(crate) fn batch(
    files: impl Iterator<Item = (ObjectId, u64)>,
    max_bytes: u64,
    mut is_cached: impl FnMut(ObjectId) -> bool,
) -> Vec<ObjectId> {
    let budget = SIBLING_PREFETCH_BYTES.min(max_bytes);
    let mut ids = Vec::new();
    let mut distinct = BTreeSet::new();
    let mut bytes = 0_u64;
    for (root, length) in files {
        if !ids.is_empty() && is_cached(root) || !distinct.insert(root) {
            continue;
        }
        let width = length + WHOLE_FILE_CANONICAL_OVERHEAD as u64;
        if bytes + width > budget {
            break;
        }
        bytes += width;
        ids.push(root);
    }
    ids
}
