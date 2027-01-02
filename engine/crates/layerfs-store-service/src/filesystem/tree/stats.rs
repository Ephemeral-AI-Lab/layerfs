//! Namespace entry counts at one immutable pin, under the saved-read budget.
use super::{
    super::{
        cache::Cached,
        paged::query::{Work, MAXIMUM_QUERY_WORK},
        root::Snap,
    },
    level::Level,
    visibility::Visibility,
};
use crate::{
    history::{
        rows::{Links, Rows},
        saved,
    },
    lookup as args,
    store::{Store, StorePorts},
};
use layerfs_content::{
    filesystem::construction::statistics::LENGTH_WINDOW, object::inode_leaf::InodeKind,
};
use layerfs_protocol::sdk::SdkValue;
use std::sync::Arc;

/// Root is excluded; links count by path and symlinks are never followed.
/// A path hidden by a `project.hide_path` marker is not part of the visible
/// tree, so it and its descendants are not counted. Logical bytes are the
/// pinned publication's recorded total (regular files, once per path) less
/// the length of each hidden regular file path that the walk reached: the
/// whole visible tree when counting completes, the recorded total less the
/// hidden files seen so far when it stops at its bound. The walk lists
/// folders in frontier order ([`Level`]), so a count that stops at its
/// bound has counted the entries that order reaches first: level by level,
/// except that a folder of more names than one window takes (256, or
/// 8 KiB of names) is listed a window at a time, its later windows behind
/// the folders queued meanwhile. The walk lists at most the budget and one
/// more name, the entry that shows the count stopped.
///
/// `path` other than `/` counts only what is below that folder (the folder
/// left out), or that one file or symlink. Its size is the summed length
/// of the visible regular files reached, counted per path as an export
/// writes them; a missing path is refused `NotFound`, a hidden one as a
/// read of it.
pub fn count(
    store: &Arc<Store>,
    reader: &StorePorts,
    snap: &Snap,
    project: &str,
    path: &str,
) -> args::Answer {
    let record = args::node_record(store, snap.node)?;
    count_resolved(store, reader, snap, record, project, path)
}

/// Count with the row that opened the snapshot. Keep only the fields
/// needed after the walk, even when the Commit carries a large merge.
pub(crate) fn count_resolved(
    store: &Arc<Store>,
    reader: &StorePorts,
    snap: &Snap,
    record: args::NodeRecord,
    project: &str,
    path: &str,
) -> args::Answer {
    let seen = Visibility::for_stack(store, record.stack(), snap.serial)?;
    let anchor = saved::Anchor::new(snap.node, &record);
    let whole = path == "/";
    let total = whole.then(|| {
        let logical = match &record {
            args::NodeRecord::Commit(r) => r.meta.statistics.logical,
            args::NodeRecord::Layer(r) => r.logical,
        };
        (logical as i64, Links::of(&record))
    });
    drop(record);
    if let Some(frontier) = seen.hidden(path) {
        return Err(Visibility::refusal(path, frontier));
    }
    // Breadth first, a frontier of folders a demand (#1303): it lists at
    // most the budget and one more, the entry that shows the count stopped.
    let cached = Cached::new(reader)?;
    let mut walker = Level::new(&cached, snap, path, MAXIMUM_QUERY_WORK + 1)?;
    let mut roots = Vec::new();
    let mut measured = 0u64;
    let mut work = Work::default();
    let (mut files, mut directories, mut symlinks) = (0, 0, 0);
    let mut reason = None;
    while let Some((path, entry)) = walker.next()? {
        if let Err(refusal) = work.step() {
            reason = Some(refusal.message);
            break;
        }
        let hidden = seen.hidden(&path).is_some();
        let value = &entry.value;
        if !hidden {
            match value.kind {
                InodeKind::RegularFile => files += 1,
                InodeKind::Directory => directories += 1,
                InodeKind::Symlink => symlinks += 1,
            }
        }
        // Subtract hidden paths from the saved total, or sum visible paths
        // below a subtree. Keep one root per path, even for hard links.
        let measure = if whole { hidden } else { !hidden };
        if measure && value.kind == InodeKind::RegularFile {
            roots.push(value.content_root);
            if roots.len() == LENGTH_WINDOW {
                measured += lengths(reader, &mut roots)?;
            }
        }
    }
    measured += lengths(reader, &mut roots)?;
    let bytes = i64::try_from(measured).unwrap_or(i64::MAX);
    // Whole-tree counts used to read saved details here. Preserve the
    // link checks after the walk, before resolving the pin's Branch.
    let (logical, at) = if let Some((logical, links)) = total {
        let mut rows = Rows::new(store);
        rows.check_links(links)?;
        (
            logical.saturating_sub(bytes),
            anchor.value(|id| rows.name(id))?,
        )
    } else {
        (bytes, anchor.value(|id| saved::branch_name(store, id))?)
    };
    let mut fields = vec![
        ("project", SdkValue::text(project)),
        ("at", at),
        ("files", SdkValue::Int(files)),
        ("directories", SdkValue::Int(directories)),
        ("symlinks", SdkValue::Int(symlinks)),
        ("others", SdkValue::Int(0)),
        ("logical", SdkValue::Int(logical.max(0))),
        ("complete", SdkValue::Bool(reason.is_none())),
    ];
    if let Some(reason) = reason {
        fields.push(("reason", SdkValue::Text(reason)));
    }
    Ok(SdkValue::Map(
        fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
    ))
}

/// The summed lengths of the file roots in `roots`, which it empties.
fn lengths(
    reader: &StorePorts,
    roots: &mut Vec<layerfs_content::object::ObjectId>,
) -> Result<u64, layerfs_protocol::sdk::SdkRefusal> {
    if roots.is_empty() {
        return Ok(0);
    }
    let lengths = reader.file_lengths(roots).map_err(args::failed)?;
    roots.clear();
    Ok(lengths.iter().sum())
}
