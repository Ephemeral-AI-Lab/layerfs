//! The plan of one file call's base reads (#818 W6). The change list, or
//! what a streamed call took ahead ([`super::ahead`]), names every path it
//! touches before any change applies, so the base reads of their walks are
//! planned level by level: each level's directory pages as one grouped
//! demand, and the children found, with the child-directory counts of
//! those directories, as one inode wave. Two more demands then bring the
//! lengths of the files named, when they are several, and the texts of
//! those a change reads. The
//! reads only fill the Workspace client's caches: every change still
//! resolves its own paths, the overlay first, so the answers stay the
//! walk's own. Planned only where the provider pays a round trip per
//! demand (PostgreSQL).
use super::mutation::{permitted, read_failure, Mutation, Result};
use super::patch::Action;
use super::recursive::overlap;
use super::run::Change;
use crate::lookup::Arg;
use layerfs_content::filesystem::PathName;
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{ContentResult, ObjectId};
use layerfs_vfs::BaseView;
use std::collections::{BTreeMap, BTreeSet};

/// Changes one plan covers (owner decision D10). `file.apply` has no cap on
/// its changes, so a longer list is planned again every this many changes
/// and what one plan holds stays bounded.
pub const PLAN_PATHS: usize = 1_024;
/// Directories one planned level demand reads.
const PLAN_DIRECTORIES: usize = 128;
/// Name bytes one planned level demand looks up.
const PLAN_BYTES: usize = 1024 * 1024;

impl Mutation<'_> {
    /// Plans the base reads of `changes` (at most [`PLAN_PATHS`]) before
    /// they apply: of their paths, and of the files they name. The plan
    /// stops at the first change refused before any read
    /// ([`refused_unread`]): that change answers its own refusal, as without
    /// a plan, and none after it applies; when it is the first, nothing is
    /// planned. A failed plan read thus refuses only at a change whose own
    /// walk reads. `streamed` changes have a content to come.
    pub fn plan(&self, changes: &[Arg<Change<'_>>], streamed: bool) -> Result<()> {
        let store = &self.workspace.store;
        if changes.is_empty() || !store.batched_reads() {
            return Ok(());
        }
        let refused = |change: &Arg<Change<'_>>| refused_unread(change, streamed);
        let planned = (changes.iter().position(refused)).unwrap_or(changes.len());
        let changes: Vec<&Change<'_>> = changes[..planned].iter().flatten().collect();
        if changes.is_empty() {
            return Ok(());
        }
        let base = self.view.base();
        let named = (changes.iter()).flat_map(|change| paths(change).into_iter().flatten());
        let known = plan(base, self.view.root_serial(), named)
            .map_err(|error| read_failure(error.into()))?;
        let (named, read) = files(&changes, &known);
        let whole = store
            .policy()
            .construction()
            .capacities()
            .whole_file_raw_limit;
        base.provide_files(named, &read, whole)
            .map_err(read_failure)
    }
}

/// The content roots of the base files that `changes` name, for their
/// lengths, and of those a change reads: a text it edits, patches or
/// copies, or one it compares with the content streamed to it. A path at or
/// below one that an earlier change names is left out: what is there is
/// that change's.
fn files(
    changes: &[&Change<'_>],
    known: &BTreeMap<&str, InodeValue>,
) -> (Vec<ObjectId>, Vec<ObjectId>) {
    let (mut named, mut read) = (Vec::new(), Vec::new());
    let mut changed = BTreeSet::new();
    for change in changes {
        let reads = match change {
            Change::Edit { .. } | Change::Streamed { .. } | Change::Cp { at: None, .. } => true,
            Change::Patch { action, .. } => *action != Action::Add,
            _ => false,
        };
        for path in paths(change).into_iter().flatten() {
            let mut above = (path.match_indices('/').map(|(at, _)| &path[..at])).chain([path]);
            let file = known.get(path).filter(|file| {
                file.kind == InodeKind::RegularFile && !above.any(|at| changed.contains(at))
            });
            named.extend(file.map(|file| file.content_root));
            read.extend(file.filter(|_| reads).map(|file| file.content_root));
            changed.insert(path);
        }
    }
    (named, read)
}

/// Whether `change` is refused before it reads anything: its arguments, or
/// the first check of its operation (`Mutation::edit`'s empty `oldText`,
/// `mkdir`'s mode, `remove` of the root, `copy` and `rename` overlap).
fn refused_unread(change: &Arg<Change<'_>>, streamed: bool) -> bool {
    match change {
        Err(_) => true,
        Ok(Change::Edit { old, .. }) => old.is_empty(),
        Ok(Change::Mkdir { path, mode }) => {
            permitted(path, InodeKind::Directory, mode.unwrap_or(0o755)).is_err()
        }
        Ok(Change::Rm { path, .. }) => *path == "/",
        Ok(Change::Cp {
            from,
            to,
            at: None,
            overwrite,
        }) => overlap(from, to, *overwrite).is_err(),
        Ok(Change::Cp { .. }) => false,
        Ok(Change::Mv { from, to }) => overlap(from, to, false).is_err(),
        Ok(Change::Write { .. } | Change::Chmod { .. } | Change::Patch { .. }) => false,
        // A listed streamed write is refused before it reads: it has no
        // streamed input.
        Ok(Change::Streamed { .. }) => !streamed,
    }
}

/// The paths one change resolves.
fn paths<'a>(change: &'a Change<'_>) -> [Option<&'a str>; 2] {
    match change {
        Change::Write { path, .. }
        | Change::Streamed { path, .. }
        | Change::Edit { path, .. }
        | Change::Patch { path, .. }
        | Change::Mkdir { path, .. }
        | Change::Chmod { path, .. }
        | Change::Rm { path, .. } => [Some(path), None],
        // a copy from another Commit reads `from` in that Commit's tree
        Change::Cp {
            from, to, at: None, ..
        }
        | Change::Mv { from, to } => [Some(from), Some(to)],
        Change::Cp { to, .. } => [Some(to), None],
    }
}

/// One level's lookups: per parent directory, its child paths and names.
type Level<'a> = BTreeMap<&'a str, (&'a str, PathName)>;

/// Reads the levels of `paths`, and answers what it found at each prefix.
fn plan<'a>(
    base: &BaseView,
    root: u64,
    paths: impl Iterator<Item = &'a str>,
) -> ContentResult<BTreeMap<&'a str, InodeValue>> {
    // Per depth, each path prefix with its parent prefix and name; the
    // root is "".
    let mut levels = Vec::<Level<'a>>::new();
    for path in paths {
        let bounds: Vec<usize> = (path.match_indices('/').map(|(at, _)| at))
            .chain([path.len()])
            .collect();
        for depth in 0..bounds.len() - 1 {
            let Ok(name) = PathName::new(&path[bounds[depth] + 1..bounds[depth + 1]]) else {
                break;
            };
            if levels.len() == depth {
                levels.push(BTreeMap::new());
            }
            levels[depth].insert(&path[..bounds[depth + 1]], (&path[..bounds[depth]], name));
        }
    }
    let mut known = BTreeMap::from([("", base.inode(root)?.value)]);
    for level in levels {
        let mut parents: BTreeMap<&str, Vec<(&str, PathName)>> = BTreeMap::new();
        for (child, (parent, name)) in level {
            parents.entry(parent).or_default().push((child, name));
        }
        // One directory's names over one wave go in several groups.
        let parents = (parents.into_iter()).flat_map(|(parent, names)| {
            let mut names = names.into_iter().peekable();
            std::iter::from_fn(move || {
                names.peek()?;
                Some((
                    parent,
                    names
                        .by_ref()
                        .take(BaseView::PLAN_SERIALS)
                        .collect::<Vec<_>>(),
                ))
            })
        });
        let groups: Vec<(InodeValue, Vec<(&str, PathName)>)> = (parents.into_iter())
            .filter_map(|(parent, names)| {
                let value = known.get(parent)?;
                (value.kind == InodeKind::Directory).then_some((*value, names))
            })
            .collect();
        let mut rest = &groups[..];
        while !rest.is_empty() {
            let (window, after) = rest.split_at(window(rest));
            rest = after;
            let wanted: Vec<(InodeValue, Vec<PathName>)> = (window.iter())
                .map(|(value, names)| (*value, names.iter().map(|(_, n)| n.clone()).collect()))
                .collect();
            for ((_, names), found) in window.iter().zip(base.plan_level(&wanted)?) {
                for ((child, _), found) in names.iter().zip(found) {
                    if let Some((_, value)) = found {
                        known.insert(*child, value);
                    }
                }
            }
        }
    }
    Ok(known)
}

/// How many of `groups` one level demand takes: at most
/// [`PLAN_DIRECTORIES`] directories, [`PLAN_BYTES`] of names and
/// [`BaseView::PLAN_SERIALS`] names, and at least one group (one
/// directory's names are split into groups of at most that many).
fn window(groups: &[(InodeValue, Vec<(&str, PathName)>)]) -> usize {
    let (mut bytes, mut names) = (0, 0);
    for (taken, (_, wanted)) in groups.iter().enumerate() {
        bytes += (wanted.iter())
            .map(|(_, name)| name.as_bytes().len())
            .sum::<usize>();
        names += wanted.len();
        let full = bytes > PLAN_BYTES || names > BaseView::PLAN_SERIALS;
        if taken == PLAN_DIRECTORIES || (taken > 0 && full) {
            return taken;
        }
    }
    groups.len()
}
