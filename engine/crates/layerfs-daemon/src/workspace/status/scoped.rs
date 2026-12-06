//! One visible name per requested inode below the status path. Binding rows
//! also need the parent of the selected path, including when that path was removed.
use super::dirty::{join, WALK};
use crate::store::BoundWorkspace;
use crate::workspace::Failure;
use layerfs_content::{filesystem::PathName, object::inode_leaf::InodeKind, ContentError};
use layerfs_store_service::OwnerClient;
use layerfs_vfs::{OverlayRead, SourceView, WorkspaceError, WorkspaceResult};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Default)]
pub(super) struct Paths {
    pub names: BTreeMap<u64, String>,
    pub removed_parents: BTreeSet<u64>,
    pub partial: bool,
}

pub(super) fn inside(path: &str, scope: &str) -> bool {
    path == scope
        || path
            .strip_prefix(scope)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Search the current overlay and its exact base. Every exit releases the source.
pub(super) fn locate(
    workspace: &BoundWorkspace,
    base: [u8; 32],
    scope: &str,
    wanted: &BTreeSet<u64>,
    whiteout_parents: &BTreeSet<u64>,
) -> Result<Paths, Failure> {
    if wanted.is_empty() {
        return Ok(Paths::default());
    }
    let op = workspace.operation().map_err(Failure::Workspace)?;
    let overlay = op.overlay();
    let route = workspace.route();
    let source = overlay
        .acquire_diagnostic_source(route)
        .map_err(Failure::Owner)?;
    let result = if source.root() != base {
        Ok(Paths {
            partial: true,
            ..Paths::default()
        })
    } else {
        op.workspace().view_for_source(source).and_then(|view| {
            let mut paths = walk(&view, overlay, scope, wanted)?;
            for &parent in whiteout_parents {
                if !paths.names.contains_key(&parent)
                    && overlay.inode(source, parent)?.is_some_and(|row| {
                        row.kind == layerfs_overlay::InodeKind::Directory && row.nlink == 0
                    })
                {
                    paths.removed_parents.insert(parent);
                }
            }
            Ok(paths)
        })
    };
    let released = overlay
        .release_base_source(route, source)
        .map_err(Failure::Owner);
    let paths = result.map_err(Failure::Workspace)?;
    released?;
    Ok(paths)
}

fn walk(
    view: &SourceView,
    overlay: &OwnerClient,
    scope: &str,
    wanted: &BTreeSet<u64>,
) -> WorkspaceResult<Paths> {
    let mut out = Paths::default();
    let mut serial = view.root_serial();
    let mut kind = InodeKind::Directory;
    let mut parts = scope.trim_start_matches('/').split('/').peekable();
    while let Some(part) = parts.next() {
        if kind != InodeKind::Directory {
            return Ok(out);
        }
        if parts.peek().is_none() && wanted.contains(&serial) {
            let (parent, _) = scope.rsplit_once('/').expect("absolute scope");
            out.names.insert(
                serial,
                if parent.is_empty() {
                    "/".to_owned()
                } else {
                    parent.to_owned()
                },
            );
        }
        let Ok(name) = PathName::new(part) else {
            return Ok(out);
        };
        (serial, kind) = match view.lookup_kind(overlay, serial, &name) {
            Ok(entry) => entry,
            Err(WorkspaceError::Content(ContentError::PathNotFound)) => return Ok(out),
            Err(error) => return Err(error),
        };
    }
    if wanted.contains(&serial) {
        out.names.insert(serial, scope.to_owned());
    }
    if kind != InodeKind::Directory || out.names.len() == wanted.len() {
        return Ok(out);
    }
    let mut queue = VecDeque::from([(serial, scope.to_owned())]);
    let mut listed = 0;
    let mut limited = false;
    while let Some((directory, path)) = queue.pop_front() {
        listed += 1;
        let mut after = None;
        loop {
            let page = match view.list(overlay, directory, after.as_deref()) {
                Ok(page) => page,
                Err(WorkspaceError::Content(ContentError::PathNotFound)) => {
                    out.partial = true;
                    break;
                }
                Err(error) => return Err(error),
            };
            for (name, serial) in &page.entries {
                if wanted.contains(serial) {
                    out.names
                        .entry(*serial)
                        .or_insert_with(|| join(&path, &String::from_utf8_lossy(name)));
                    if out.names.len() == wanted.len() {
                        return Ok(out);
                    }
                }
            }
            let serials: Vec<_> = page.entries.iter().map(|(_, serial)| *serial).collect();
            // An inode keeps its kind for its lifetime. The base answers all
            // inherited serials in one batch; only locally born serials need
            // overlay jobs to decide whether to descend.
            let base = view.base().values(&serials)?;
            for ((name, serial), value) in page.entries.into_iter().zip(base) {
                let kind = match value {
                    Some(value) => value.kind,
                    None => match view.kinds(overlay, &[serial]) {
                        Ok(kinds) => kinds[0],
                        Err(WorkspaceError::Content(ContentError::PathNotFound)) => {
                            out.partial = true;
                            continue;
                        }
                        Err(error) => return Err(error),
                    },
                };
                if kind == InodeKind::Directory {
                    if queue.len() == WALK - listed {
                        limited = true;
                        break;
                    }
                    queue.push_back((serial, join(&path, &String::from_utf8_lossy(&name))));
                }
            }
            match page.continuation {
                Some(next) => after = Some(next),
                None => break,
            }
        }
    }
    out.partial |= limited;
    Ok(out)
}
