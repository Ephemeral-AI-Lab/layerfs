//! rename: one atomic move, with replacement, parent effects and cycle refusal.
use crate::eval::{refuse, touched, Eval};
use crate::remove::{dereferenced, unbind};
use crate::{Refusal, Time, WorkspaceError, WorkspaceResult};
use layerfs_content::filesystem::limits::MAXIMUM_PATH_COMPONENTS;
use layerfs_content::filesystem::PathName;
use layerfs_overlay::{Binding, Changes, DirectoryEntryChange, Inode, InodeKind};

pub(crate) struct Move<'a> {
    pub parent: u64,
    pub name: &'a PathName,
    pub new_parent: u64,
    pub new_name: &'a PathName,
    pub replace: bool,
    pub path: Option<&'a [PathName]>,
}
/// Proves the destination parent is not the moved directory or beneath it.
/// Directories have exactly one binding, so resolving the declared path from
/// the root in the current view is the destination's whole ancestry. The walk
/// is bounded by the canonical path-component limit and reads only point rows
/// plus immutable base facts; no reverse index or subtree walk is used.
///
/// A kernel request carries serials only. Its evidence is the connection's
/// retained parent index instead: one row per kernel-known directory, written
/// by the transactions that looked it up, created it or moved it, with the
/// name it had there, and read here in the publishing job. It is engine
/// state, not a caller's claim. An install never rewrites those rows, and a
/// merged install can move a directory the kernel still holds as a cwd or an
/// open descriptor without any LOOKUP refreshing its row. So every link of
/// the chain is checked against the current view in this job: its parent
/// must still bind its name to it. Directories have exactly one binding, so
/// a chain whose every link holds is the destination's whole current
/// ancestry. A link that no longer holds is refused as a mismatch (EINVAL);
/// the kernel's next LOOKUP of that directory records its current place.
fn outside(eval: &mut Eval<'_>, moved: u64, action: &Move<'_>) -> WorkspaceResult<Option<()>> {
    if let Some((db, mount)) = eval.kernel {
        let chain = db.kernel_ancestors(mount, action.new_parent)?;
        let mut decided = true;
        for link in &chain {
            let name = PathName::from_bytes(&link.name)
                .map_err(|_| WorkspaceError::Refused(Refusal::AncestryMismatch))?;
            let local = eval.rows.inode(link.parent)?;
            let layers = eval.layers(link.parent, &name)?;
            match eval.bound(link.parent, local.as_ref(), &name, layers) {
                None => decided = false,
                Some(Some(serial)) if serial == link.serial => {}
                Some(_) => return refuse(Refusal::AncestryMismatch),
            }
        }
        if !decided {
            return Ok(None);
        }
        if chain.iter().any(|link| link.serial == moved) {
            return refuse(Refusal::Invalid);
        }
        return Ok(Some(()));
    }
    let Some(path) = action.path else {
        return refuse(Refusal::AncestryRequired);
    };
    if path.len() > MAXIMUM_PATH_COMPONENTS {
        return refuse(Refusal::Invalid);
    }
    let mut current = eval.root;
    for step in path {
        if current == moved {
            return refuse(Refusal::Invalid);
        }
        let local = eval.rows.inode(current)?;
        let layers = eval.layers(current, step)?;
        match eval.bound(current, local.as_ref(), step, layers) {
            None => return Ok(None),
            Some(None) => return refuse(Refusal::AncestryMismatch),
            Some(Some(next)) => current = next,
        }
    }
    if current != action.new_parent {
        return refuse(Refusal::AncestryMismatch);
    }
    if current == moved {
        return refuse(Refusal::Invalid);
    }
    Ok(Some(()))
}
/// Outer None: undecided this round. Inner None: successful with no change.
pub(crate) fn rename(
    eval: &mut Eval<'_>,
    action: Move<'_>,
    now: Time,
) -> WorkspaceResult<Option<Option<Changes>>> {
    let same = action.parent == action.new_parent;
    let from = eval.directory(action.parent)?;
    let to = if same {
        from.clone()
    } else {
        eval.directory(action.new_parent)?
    };
    let from_layers = eval.layers(action.parent, action.name)?;
    let moved = match eval.bound(action.parent, from.as_ref(), action.name, from_layers) {
        Some(Some(serial)) => eval.target(serial)?,
        Some(None) if from.is_some() => return refuse(Refusal::Missing),
        _ => None,
    };
    let to_layers = eval.layers(action.new_parent, action.new_name)?;
    let replaced: Option<Option<Inode>> =
        match eval.bound(action.new_parent, to.as_ref(), action.new_name, to_layers) {
            Some(Some(serial)) => eval.target(serial)?.map(Some),
            Some(None) => Some(None),
            None => None,
        };
    let inherited = eval.inherited(action.parent, from.as_ref(), action.name, from_layers);
    let proven = match &moved {
        Some(inode) if inode.kind == InodeKind::Directory && !same => {
            outside(eval, inode.serial, &action)?
        }
        _ => Some(()),
    };
    let (Some(from), Some(to), Some(moved), Some(replaced), Some(inherited), Some(())) =
        (from, to, moved, replaced, inherited, proven)
    else {
        return Ok(None);
    };
    if let Some(old) = &replaced {
        // NOREPLACE tests the destination name, even if it aliases the source.
        if !action.replace {
            return refuse(Refusal::Exists);
        }
        if old.serial == moved.serial {
            return Ok(Some(None));
        }
        match (
            moved.kind == InodeKind::Directory,
            old.kind == InodeKind::Directory,
        ) {
            (true, false) => return refuse(Refusal::NotDirectory),
            (false, true) => return refuse(Refusal::IsDirectory),
            (true, true) if old.entries != 0 => return refuse(Refusal::NotEmpty),
            _ => {}
        }
    }
    // The source parent loses the moved binding; the destination gains it and
    // loses the binding it replaces. In one parent the moved binding only
    // changes its name, so the row's net change is the replaced binding alone.
    let lost = replaced.as_ref().map(|old| old.kind);
    let mut inodes = if same {
        match lost {
            Some(lost) => vec![touched(&from, now, None, Some(lost))?],
            None => vec![touched(&from, now, Some(moved.kind), Some(moved.kind))?],
        }
    } else {
        vec![
            touched(&from, now, None, Some(moved.kind))?,
            touched(&to, now, Some(moved.kind), lost)?,
        ]
    };
    // A regular file put in place of another offers that one to its Commit
    // as a delta base (#352 F-063): writers that save by writing a new file
    // and renaming it over the old leave no base file of the same inode.
    let predecessor = replaced
        .as_ref()
        .filter(|old| old.kind == InodeKind::File && moved.kind == InodeKind::File)
        .map(|old| (moved.serial, old.serial));
    if let Some(old) = &replaced {
        inodes.push(dereferenced(old));
    }
    // The moved inode keeps its serial and attributes: no row for it, and no
    // row for anything beneath a moved directory. A moved or renamed
    // directory's retained kernel parent and name follow it.
    Ok(Some(Some(Changes {
        open: None,
        created: None,
        detached: None,
        moved_directory: (moved.kind == InodeKind::Directory)
            .then_some((moved.serial, action.new_parent)),
        inodes,
        directory_entries: vec![
            unbind(action.parent, action.name, inherited),
            DirectoryEntryChange {
                parent: action.new_parent,
                name: action.new_name.as_bytes().to_vec(),
                binding: Binding::Bound {
                    serial: moved.serial,
                    inherited: false,
                },
            },
        ],
        cell: None,
        write: None,
        #[cfg(all(target_os = "linux", feature = "smb-acl"))]
        smb: None,
        #[cfg(windows)]
        windows_acl: None,
        #[cfg(windows)]
        windows_flags: None,
        claims: None,
        predecessor,
    })))
}
