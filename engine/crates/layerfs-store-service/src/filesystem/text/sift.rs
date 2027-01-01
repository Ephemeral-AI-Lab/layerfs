//! Looks at the files one window of a `file.grep` gathered in the order the
//! Store holds them, before the page takes them in walk order.
//!
//! Most files have no line for the page and are done with as soon as they are
//! unpacked; nothing of them is kept. Of those that have one it keeps the text
//! of the first the page can still take, and looks at none past them. The page
//! then goes through the window in walk order, and only what is kept is
//! searched again, for its lines.
use super::{grep, search::Reuse};
use crate::filesystem::cache::{wide_batches, Cached, MEMO, ROOTS, ROOT_BYTES, WIDE_ROOTS};
use crate::lookup as args;
use crate::store::PortError;
use layerfs_content::{
    encode_whole_file_payload, file::FileView, filesystem::tree::entries::EntryFacts,
    object::IdentityMap, AuthenticatedObjects, ObjectId,
};
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_storage::StorageError;
use std::{cell::Cell, collections::BTreeMap};

/// What one call searches for.
#[derive(Clone, Copy)]
pub struct Needle<'p> {
    pub pattern: &'p str,
    pub fold: bool,
    pub options: &'p grep::Options,
}

impl Needle<'_> {
    /// Whether raw whole-file payload `bytes` has no line for the page, and
    /// then whether it is binary; `None` when it has one, or fails as its turn
    /// will show.
    fn missing_bytes(self, bytes: &[u8]) -> Option<bool> {
        if self.options.absent_bytes(bytes) {
            return Some(false);
        }
        let scanned = if self.options.uses_literal_scan() {
            let max_line = self.options.summary().then_some(grep::MATCH_BYTES);
            super::search::matches_bytes(bytes, self.pattern, self.fold, max_line)
        } else {
            self.options.has_match_bytes(bytes, self.pattern, self.fold)
        };
        match scanned {
            Ok(true) => None,
            Ok(false) => Some(false),
            Err(refusal) => (refusal.code == "Binary").then_some(true),
        }
    }
}

/// What a look at a window's files found.
#[derive(Default)]
pub struct Sifted {
    /// The contents without a line for the page, and whether each is binary.
    pub none: IdentityMap<bool>,
    /// The texts kept, and the roots of the chunked files.
    pub views: IdentityMap<FileView>,
    /// The groups with a file that could not be read, by their first files, and
    /// the failure of each, which refuses the page when it comes there. The first
    /// one is last.
    pub refused: Vec<(ObjectId, SdkRefusal)>,
    /// The whole files with a line for the page, and the bytes of their texts.
    hits: (usize, usize),
}

impl Sifted {
    /// How many files to look at next, after `files` of them, for a page that
    /// needed `need` lines before them: four times as many while few have a
    /// line, and about as many as fill the page, or hold the texts a window
    /// keeps, where many do.
    pub fn ahead(&self, files: usize, need: usize) -> usize {
        let wide = (4 * files).min(MEMO);
        let (hits, bytes) = self.hits;
        let next = match hits {
            0 => wide,
            _ => wide
                .min(files.saturating_mul(need.saturating_sub(hits)) / hits)
                .min(files * ROOT_BYTES / bytes.max(1)),
        };
        next.max(1).next_multiple_of(ROOTS)
    }
}

/// The contents `first` names by their first place in a window, in groups: of
/// at most [`ROOTS`] files, and [`ROOT_BYTES`] together. A page reads a whole
/// group or nothing of it, so what it refuses does not hang on how far ahead
/// the window looks.
fn groups(first: &IdentityMap<(usize, u64)>) -> Vec<(usize, Vec<ObjectId>)> {
    let mut order: Vec<(usize, ObjectId, u64)> = first
        .iter()
        .map(|(id, (at, len))| (*at, *id, *len))
        .collect();
    order.sort_unstable_by_key(|(at, _, _)| *at);
    let mut groups = Vec::new();
    for files in order.chunk_by(|(a, _, _), (b, _, _)| a / ROOTS == b / ROOTS) {
        // A chunked file's root is as small as any.
        let lengths: Vec<u64> = files.iter().map(|(_, _, len)| *len).collect();
        for run in wide_batches(&lengths) {
            let files = &files[run];
            groups.push((files[0].0, files.iter().map(|(_, id, _)| *id).collect()));
        }
    }
    groups
}

/// Looks at the files of `window` whose contents `reuse` does not know, for a
/// page that `need` more lines fill; `None` where the Store has no range reads.
pub fn sift(
    cached: &Cached,
    needle: Needle<'_>,
    reuse: &Reuse,
    window: &[(String, EntryFacts)],
    need: usize,
) -> Result<Option<Sifted>, SdkRefusal> {
    let mut first: IdentityMap<(usize, u64)> =
        IdentityMap::with_capacity_and_hasher(window.len(), Default::default());
    for (at, (_, entry)) in window.iter().enumerate() {
        let id = entry.value.content_root;
        if !reuse.kept(&id) {
            first.entry(id).or_insert((at, 0));
        }
    }
    let mut ids: Vec<ObjectId> = first.keys().copied().collect();
    ids.sort_unstable();
    let Some(placed) = cached.places_sorted_unique(&ids)? else {
        return Ok(None);
    };
    for (id, place) in &placed.whole {
        if let Ok(len) = place.payload_length() {
            if let Some((_, len_slot)) = first.get_mut(id) {
                *len_slot = len as u64;
            }
        }
    }
    let groups = groups(&first);
    let (mut none, mut kept, mut failed) = (
        IdentityMap::default(),
        BTreeMap::new(),
        IdentityMap::default(),
    );
    for id in placed.missing {
        let missing = PortError::Storage(StorageError::ObjectMissing(id));
        failed.insert(id, args::failed(missing));
    }
    // Where in the window the first group begins that the page cannot come to:
    // each file kept gives it a line at least.
    let (mut bytes, last) = (0, Cell::new(usize::MAX));
    let mut hits = (0, 0);
    let wanted = |id: &ObjectId| last.get() == usize::MAX || first[id].0 < last.get();
    cached.scan_bytes(&placed.whole, &wanted, &mut |id, payload| {
        let (at, payload) = match payload {
            Ok(payload) => (first[&id].0, payload),
            Err(refusal) => {
                failed.insert(id, refusal);
                return;
            }
        };
        if let Some(binary) = needle.missing_bytes(payload) {
            none.insert(id, binary);
            return;
        }
        let view = match encode_whole_file_payload(payload)
            .and_then(|canonical| FileView::from_canonical(id, canonical))
        {
            Ok(view) => view,
            Err(error) => {
                failed.insert(id, args::content(error));
                return;
            }
        };
        bytes += view.logical_len();
        hits = (hits.0 + 1, hits.1 + view.logical_len() as usize);
        kept.insert(at, view);
        // A text let go for its bytes alone is read again at its turn.
        while kept.len() > need || bytes > ROOT_BYTES as u64 {
            let Some((_, view)) = kept.pop_last() else {
                break;
            };
            bytes -= view.logical_len();
        }
        if kept.len() == need {
            let end = kept.last_key_value().map_or(usize::MAX, |(at, _)| *at);
            let next = groups.partition_point(|(from, _)| *from <= end);
            last.set(groups.get(next).map_or(usize::MAX, |(from, _)| *from));
        }
    })?;
    let mut views: IdentityMap<FileView> =
        kept.into_values().map(|view| (view.root(), view)).collect();
    let roots: Vec<ObjectId> = placed.other.into_iter().filter(wanted).collect();
    let chunk_width = if cached.wide() { WIDE_ROOTS } else { ROOTS };
    for roots in roots.chunks(chunk_width) {
        // Each its own result: the page may end before one that fails.
        let each = cached.read_canonical_each(roots).map_err(args::content)?;
        for (root, read) in roots.iter().zip(each) {
            match read.and_then(|canonical| FileView::from_canonical(*root, canonical)) {
                Ok(view) => drop(views.insert(*root, view)),
                Err(error) => drop(failed.insert(*root, args::content(error))),
            }
        }
    }
    let refused = (groups.into_iter().rev())
        .filter(|(from, _)| *from < last.get())
        .filter_map(|(_, files)| {
            let refusal = files.iter().find_map(|id| failed.remove(id))?;
            Some((files[0], refusal))
        })
        .collect();
    Ok(Some(Sifted {
        none,
        views,
        refused,
        hits,
    }))
}
