//! Three-way merge of attribute trees, key by key (#1395).
//!
//! When both sides of a merge change one inode's metadata and any side keeps
//! it as a tree, [`merge_attributes`] reads the distinct root pages of base,
//! ours, theirs and the decided entry in one batch, and walks the trees
//! together in key order, one leaf of each at a time: memory stays bounded by
//! four pages whatever the trees hold, equal trees are read once and no root
//! page is read twice. The one walk finds each tree's mode and mtime and
//! merges every other key: a key one side changed takes that side's value, a
//! key both changed the same way takes that value, and a key changed two ways
//! takes the decided tree's value and is reported. A value moves by its root
//! and is never read (value roots are canonical, so equal roots are equal
//! values); only mode and mtime values are read, each distinct one once. Up to
//! [`KEPT_IN_MEMORY`] kept keys are held for the build; a merge that keeps
//! more walks the trees again to build. An inline form holds no other key.

use crate::error::{ContentError, ContentResult};
use crate::filesystem::limits::PORTABLE_ATTRIBUTE_DOMAIN;
use crate::filesystem::objects::FilesystemObjects;
use crate::filesystem::tree::attribute::build::AttributeTreeBuilder;
use crate::filesystem::tree::attribute::codec::AttributeEntry;
use crate::filesystem::tree::attribute::keys::{AttributeKey, PORTABLE_KEYS};
use crate::filesystem::tree::attribute::patch::{AttributePatchWork, PageCursor};
use crate::filesystem::tree::attribute::portable::PortableMetadata;
use crate::filesystem::tree::attribute::read::decode_checked;
use crate::filesystem::tree::attribute::value::{emit_value, read_value};
use crate::object::inode_leaf::{InodeKind, InodeMetadata};
use crate::object::{AuthenticatedObjects, ObjectId};

/// Kept keys held for the build; a merge that keeps more walks the trees a
/// second time instead of holding them all.
const KEPT_IN_MEMORY: usize = 64;

/// What merging the metadata of base, ours, theirs and decided gave.
#[derive(Debug)]
pub(crate) struct AttributeMerge {
    /// Mode and mtime of base, ours, theirs and decided.
    pub(crate) portable: [PortableMetadata; 4],
    /// True when any side holds a key besides the portable two.
    pub(crate) other: bool,
    /// True when the result holds such a key.
    pub(crate) kept: bool,
    /// True when such a key was changed two different ways.
    pub(crate) conflicted: bool,
    /// For ours, theirs and decided: whether its keys besides the portable
    /// two are exactly the result's, with the same values.
    pub(crate) matches: [bool; 3],
    /// The kept keys in key order; `None` when there are more than
    /// [`KEPT_IN_MEMORY`].
    entries: Option<Vec<AttributeEntry>>,
    /// The four trees (`None` for an inline form), and for each the first of
    /// them equal to it: only that one is read.
    trees: [Option<ObjectId>; 4],
    first: [usize; 4],
}

/// The value one key takes from base, ours, theirs and decided, and whether
/// it was changed two ways.
fn decide([base, ours, theirs, decided]: [Option<ObjectId>; 4]) -> (Option<ObjectId>, bool) {
    if ours == base {
        (theirs, false)
    } else if theirs == base || theirs == ours {
        (ours, false)
    } else {
        (decided, true)
    }
}

/// Merges the metadata `sides` (base, ours, theirs, decided, of `kinds`):
/// their mode and mtime, and every other key three-way.
pub(crate) fn merge_attributes(
    reader: &dyn AuthenticatedObjects,
    sides: [InodeMetadata; 4],
    kinds: [InodeKind; 4],
) -> ContentResult<AttributeMerge> {
    let trees = sides.map(|side| side.root());
    let first: [usize; 4] = std::array::from_fn(|index| {
        trees[..index]
            .iter()
            .position(|tree| *tree == trees[index])
            .unwrap_or(index)
    });
    // Each distinct root page, in one batch.
    let distinct: Vec<(usize, ObjectId)> = (0..4)
        .filter(|&index| first[index] == index)
        .filter_map(|index| trees[index].map(|root| (index, root)))
        .collect();
    let ids: Vec<ObjectId> = distinct.iter().map(|(_, root)| *root).collect();
    let pages = reader.read_canonical_batch(&ids)?;
    if pages.len() != ids.len() {
        return Err(ContentError::BatchCardinality {
            requested: ids.len(),
            returned: pages.len(),
        });
    }
    let mut work = AttributePatchWork::default();
    let mut cursors: [Option<PageCursor>; 4] = Default::default();
    for ((index, _), canonical) in distinct.iter().zip(&pages) {
        let page = decode_checked(canonical, None)?;
        cursors[*index] = Some(PageCursor::from_root(page, &mut work));
    }
    drop(pages);
    let mut portable_roots = [[None; 2]; 4];
    let (mut other, mut kept, mut conflicted, mut matches) = (false, false, false, [true; 3]);
    let mut entries = Some(Vec::new());
    walk(reader, cursors, &mut work, |key, values| {
        if key.is_portable() {
            let field = usize::from(key.is_mtime());
            for (roots, value) in portable_roots.iter_mut().zip(values) {
                roots[field] = value;
            }
            return Ok(());
        }
        other = true;
        let sides = first.map(|index| values[index]);
        let (value, two_ways) = decide(sides);
        conflicted |= two_ways;
        for (matches, side) in matches.iter_mut().zip(&sides[1..]) {
            *matches &= *side == value;
        }
        if let Some(value_root) = value {
            kept = true;
            match entries.as_mut().filter(|list| list.len() < KEPT_IN_MEMORY) {
                Some(list) => list.push(AttributeEntry { key, value_root }),
                None => entries = None,
            }
        }
        Ok(())
    })?;
    // Mode and mtime: an inline row's, or a tree's values, each read once.
    let mut values: Vec<(ObjectId, Vec<u8>)> = Vec::new();
    let mut portable = |index: usize| -> ContentResult<PortableMetadata> {
        let kind = kinds[index];
        let metadata = match sides[index] {
            InodeMetadata::Inline(metadata) => metadata,
            InodeMetadata::Root(_) => {
                let [mode, mtime] = portable_roots[first[index]];
                let mode = value(reader, &mut values, mode, 4, "mode missing")?;
                let mtime = value(reader, &mut values, mtime, 12, "mtime missing")?;
                let (mtime_seconds, mtime_nanoseconds) = PortableMetadata::decode_mtime(&mtime)?;
                PortableMetadata {
                    mode: PortableMetadata::decode_mode(&mode, kind)?,
                    mtime_seconds,
                    mtime_nanoseconds,
                }
            }
        };
        metadata.validate(kind)?;
        Ok(metadata)
    };
    let portable = [portable(0)?, portable(1)?, portable(2)?, portable(3)?];
    Ok(AttributeMerge {
        portable,
        other,
        kept,
        conflicted,
        matches,
        entries,
        trees,
        first,
    })
}

/// One mode or mtime value's bytes, read once per distinct root.
fn value(
    reader: &dyn AuthenticatedObjects,
    read: &mut Vec<(ObjectId, Vec<u8>)>,
    root: Option<ObjectId>,
    maximum_bytes: usize,
    missing: &'static str,
) -> ContentResult<Vec<u8>> {
    let root = root.ok_or(ContentError::InvalidRecord(missing))?;
    if let Some((_, bytes)) = read.iter().find(|(id, _)| *id == root) {
        return Ok(bytes.clone());
    }
    let bytes = read_value(reader, root, maximum_bytes)?;
    read.push((root, bytes.clone()));
    Ok(bytes)
}

/// The attribute tree of the merged `portable` fields and the keys `merge`
/// kept, built once by the canonical builder.
pub(crate) fn merged_tree(
    reader: &dyn AuthenticatedObjects,
    objects: &mut FilesystemObjects<'_>,
    merge: AttributeMerge,
    kind: InodeKind,
    portable: PortableMetadata,
) -> ContentResult<ObjectId> {
    let (mode, mtime) = (portable.mode_bytes(kind)?, portable.mtime_bytes()?);
    let mut fields = Vec::with_capacity(PORTABLE_KEYS.len());
    for (name, value) in PORTABLE_KEYS.into_iter().zip([&mode[..], &mtime[..]]) {
        fields.push(AttributeEntry {
            key: AttributeKey::new(PORTABLE_ATTRIBUTE_DOMAIN.to_owned(), name.to_vec())?,
            value_root: emit_value(objects, value)?,
        });
    }
    let mut fields = fields.into_iter().peekable();
    let mut builder = AttributeTreeBuilder::new();
    let mut push = |entry: AttributeEntry| -> ContentResult<()> {
        while let Some(field) = fields.next_if(|field| field.key < entry.key) {
            builder.push(objects, field)?;
        }
        builder.push(objects, entry)
    };
    let (trees, first) = (merge.trees, merge.first);
    match merge.entries {
        Some(entries) => {
            for entry in entries {
                push(entry)?;
            }
        }
        None => {
            // More kept keys than are held: walk the trees again.
            let mut work = AttributePatchWork::default();
            let mut cursors: [Option<PageCursor>; 4] = Default::default();
            for (index, cursor) in cursors.iter_mut().enumerate() {
                if let (true, Some(root)) = (first[index] == index, trees[index]) {
                    *cursor = Some(PageCursor::new(reader, root, &mut work)?);
                }
            }
            walk(reader, cursors, &mut work, |key, values| {
                if key.is_portable() {
                    return Ok(());
                }
                match decide(first.map(|index| values[index])) {
                    (Some(value_root), _) => push(AttributeEntry { key, value_root }),
                    (None, _) => Ok(()),
                }
            })?;
        }
    }
    for field in fields {
        builder.push(objects, field)?;
    }
    builder.finish(objects)
}

/// Walks the trees of `cursors` together in key order and hands `visit` each
/// key with the value root every tree holds for it (none for a tree without
/// a cursor).
fn walk(
    reader: &dyn AuthenticatedObjects,
    mut cursors: [Option<PageCursor>; 4],
    work: &mut AttributePatchWork,
    mut visit: impl FnMut(AttributeKey, [Option<ObjectId>; 4]) -> ContentResult<()>,
) -> ContentResult<()> {
    let mut heads: [Option<AttributeEntry>; 4] = Default::default();
    for (head, cursor) in heads.iter_mut().zip(&mut cursors) {
        *head = next(reader, cursor, work)?;
    }
    while let Some(key) = heads
        .iter()
        .flatten()
        .map(|entry| &entry.key)
        .min()
        .cloned()
    {
        let mut values = [None; 4];
        for ((head, cursor), value) in heads.iter_mut().zip(&mut cursors).zip(&mut values) {
            if head.as_ref().is_some_and(|entry| entry.key == key) {
                *value = head.take().map(|entry| entry.value_root);
                *head = next(reader, cursor, work)?;
            }
        }
        visit(key, values)?;
    }
    Ok(())
}

/// The next entry of an attribute tree's cursor; none without one.
fn next(
    reader: &dyn AuthenticatedObjects,
    cursor: &mut Option<PageCursor>,
    work: &mut AttributePatchWork,
) -> ContentResult<Option<AttributeEntry>> {
    match cursor {
        Some(cursor) => cursor.next(reader, work),
        None => Ok(None),
    }
}
