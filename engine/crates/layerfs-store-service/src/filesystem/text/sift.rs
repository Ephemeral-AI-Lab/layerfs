//! Looks at the files one window of a `file.grep` gathered in the order the
//! Store holds them, before the page takes them in walk order.
//!
//! Most files have no line for the page and are done with as soon as they are
//! unpacked; nothing of them is kept. Of those that have one it keeps the text
//! of the first the page can still take, and looks at none past them. The page
//! then goes through the window in walk order, and only what is kept is
//! searched again, for its lines.
use super::{grep, search::Reuse};
use crate::filesystem::cache::{wide_batches, Cached, MEMO, ROOTS, ROOT_BYTES};
use crate::lookup as args;
use crate::store::PortError;
use layerfs_content::{
    file::FileView, filesystem::tree::entries::EntryFacts, AuthenticatedObjects, ObjectId,
};
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_storage::{read::Place, StorageError};
use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap},
};

/// What one call searches for.
#[derive(Clone, Copy)]
pub struct Needle<'p> {
    pub pattern: &'p str,
    pub fold: bool,
    pub options: &'p grep::Options,
}

impl Needle<'_> {
    /// Whether the file `entry`, its text in `view`, has no line for the page,
    /// and then whether it is binary; `None` when it has one, or fails as its
    /// turn will show.
    fn missing(
        self,
        reader: &dyn AuthenticatedObjects,
        entry: &EntryFacts,
        view: FileView,
    ) -> Option<bool> {
        if self.options.absent(Some(&view)) {
            return Some(false);
        }
        let (pattern, fold, mut met) = (self.pattern, self.fold, false);
        let scanned = if self.options.uses_literal_scan() {
            super::search::matches(reader, entry, Some(view), 0, pattern, fold, |_, _| {
                met = true;
                Ok(false)
            })
        } else {
            let (options, view) = (self.options, Some(view));
            options.scan_from(reader, entry, view, pattern, fold, 0, 1, 0, |_, _, _| {
                met = true;
                false
            })
        };
        match scanned {
            _ if met => None,
            Ok(()) => Some(false),
            Err(refusal) => (refusal.code == "Binary").then_some(true),
        }
    }
}

/// What a look at a window's files found.
#[derive(Default)]
pub struct Sifted {
    /// The contents without a line for the page, and whether each is binary.
    pub none: HashMap<ObjectId, bool>,
    /// The texts kept, and the roots of the chunked files.
    pub views: HashMap<ObjectId, FileView>,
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
fn groups(
    first: &HashMap<ObjectId, usize>,
    whole: &[(ObjectId, Place)],
) -> Vec<(usize, Vec<ObjectId>)> {
    let bytes: HashMap<ObjectId, u64> = (whole.iter())
        .filter_map(|(id, place)| Some((*id, place.payload_length().ok()? as u64)))
        .collect();
    let mut order: Vec<(usize, ObjectId)> = first.iter().map(|(id, at)| (*at, *id)).collect();
    order.sort_unstable_by_key(|(at, _)| *at);
    let mut groups = Vec::new();
    for files in order.chunk_by(|(a, _), (b, _)| a / ROOTS == b / ROOTS) {
        // A chunked file's root is as small as any.
        let lengths: Vec<u64> = (files.iter())
            .map(|(_, id)| bytes.get(id).copied().unwrap_or(0))
            .collect();
        for run in wide_batches(&lengths) {
            let files = &files[run];
            groups.push((files[0].0, files.iter().map(|(_, id)| *id).collect()));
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
    let mut first = HashMap::with_capacity(window.len());
    for (at, (_, entry)) in window.iter().enumerate() {
        let id = entry.value.content_root;
        if !reuse.kept(&id) {
            first.entry(id).or_insert(at);
        }
    }
    let ids: Vec<ObjectId> = first.keys().copied().collect();
    let Some(placed) = cached.places(&ids)? else {
        return Ok(None);
    };
    let groups = groups(&first, &placed.whole);
    let (mut none, mut kept, mut failed) = (HashMap::new(), BTreeMap::new(), HashMap::new());
    for id in placed.missing {
        let missing = PortError::Storage(StorageError::ObjectMissing(id));
        failed.insert(id, args::failed(missing));
    }
    // Where in the window the first group begins that the page cannot come to:
    // each file kept gives it a line at least.
    let (mut bytes, last) = (0, Cell::new(usize::MAX));
    let mut hits = (0, 0);
    let wanted = |id: &ObjectId| first[id] < last.get();
    cached.scan(&placed.whole, &wanted, &mut |id, view| {
        let (at, view) = match view {
            Ok(view) => (first[&id], view),
            Err(refusal) => {
                failed.insert(id, refusal);
                return;
            }
        };
        if let Some(binary) = needle.missing(cached, &window[at].1, view.clone()) {
            none.insert(id, binary);
            return;
        }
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
    let mut views: HashMap<ObjectId, FileView> =
        kept.into_values().map(|view| (view.root(), view)).collect();
    let roots: Vec<ObjectId> = placed.other.into_iter().filter(wanted).collect();
    for roots in roots.chunks(ROOTS) {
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
