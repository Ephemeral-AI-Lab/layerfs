//! Check the last name of a local file while collecting the serials a merge
//! changed for the live-row fence. Only an automatic Workspace merge can
//! replace unpublished local work here. A missing row in a completed inode
//! table means no name remains, even after dropping an entire directory.

use super::live::{LOCATE_DIRECTORIES, OVERLAP_WINDOW};
use crate::store::{BoundWorkspace, CommitError};
use layerfs_content::{
    compare::{inode_differences, DifferenceWork},
    filesystem::{
        tree::entries::{locate, TreeTable},
        FilesystemRootId,
    },
    object::inode_leaf::{InodeKind, InodeMetadata, InodeValue},
    AuthenticatedObjects, ContentResult,
};
use layerfs_history::{BranchSnapshot, CommitVia};
use layerfs_vfs::WorkspaceError;

pub(super) enum Stage {
    First(FilesystemRootId),
    Lane {
        captured: FilesystemRootId,
        previous: FilesystemRootId,
    },
}

#[derive(Default)]
pub(super) struct Changes {
    pub(super) serials: Vec<u64>,
    /// A locally created file survived under a different serial at this
    /// head. Another merge could drop that serial without touching ours.
    pub(super) adopted: bool,
}

impl BoundWorkspace {
    pub(super) fn checked_changes(
        &self,
        reader: &dyn AuthenticatedObjects,
        bound: &BranchSnapshot,
        via: CommitVia,
        stage: Stage,
        merged: FilesystemRootId,
    ) -> Result<Changes, CommitError> {
        let (from, captured, lane) = match stage {
            Stage::First(root) => (root, root, false),
            Stage::Lane { captured, previous } => (previous, captured, true),
        };
        let mut changes = Changes::default();
        if from == merged {
            return Ok(changes);
        }
        let before = TreeTable::open(reader, from)?;
        let after = TreeTable::open(reader, merged)?;
        // A conflicted local base may itself contain unpublished files. Use
        // history, except for the capture covered by a known publication
        // whose writeback install folded back (resolve.rs).
        let protect = via == CommitVia::Workspace;
        let base = if protect {
            self.pending
                .lock()
                .map_err(|_| CommitError::Workspace(WorkspaceError::BindingPoisoned))?
                .as_ref()
                .and_then(|p| p.merge_base)
                .unwrap_or(bound.effective_root)
        } else {
            bound.effective_root
        };
        let mut check = Removed {
            reader,
            after,
            base: FilesystemRootId(base),
            captured,
            lane,
            tables: None,
            before,
            ids: Vec::new(),
            originals: Vec::new(),
            loss: None,
            adopted: false,
        };
        inode_differences(
            reader,
            Some(&before),
            &after,
            &mut DifferenceWork::default(),
            |serial, old, new| {
                changes.serials.push(serial);
                if protect
                    && check.loss.is_none()
                    && new.is_none()
                    && old.is_some_and(|v| v.kind != InodeKind::Directory)
                {
                    check.ids.push(serial);
                    if !lane {
                        check.originals.push(old.copied());
                    }
                    if check.ids.len() == OVERLAP_WINDOW {
                        check.inspect()?;
                    }
                }
                Ok(())
            },
        )?;
        check.inspect()?;
        if let Some((serial, path)) = check.loss {
            return Err(CommitError::LocalFileLoss { serial, path });
        }
        changes.adopted = check.adopted;
        Ok(changes)
    }
}

struct Removed<'a> {
    reader: &'a dyn AuthenticatedObjects,
    after: TreeTable,
    base: FilesystemRootId,
    captured: FilesystemRootId,
    lane: bool,
    tables: Option<(TreeTable, TreeTable)>,
    before: TreeTable,
    ids: Vec<u64>,
    originals: Vec<Option<InodeValue>>,
    loss: Option<(u64, Option<String>)>,
    adopted: bool,
}

impl Removed<'_> {
    fn inspect(&mut self) -> ContentResult<()> {
        if self.ids.is_empty() || self.loss.is_some() {
            return Ok(());
        }
        let reader = self.reader;
        let (base, local) = match self.tables {
            Some(pair) => pair,
            None => {
                let pair = (
                    TreeTable::open(reader, self.base)?,
                    if self.lane {
                        TreeTable::open(reader, self.captured)?
                    } else {
                        self.before
                    },
                );
                self.tables = Some(pair);
                pair
            }
        };
        let old = base.values(reader, &self.ids)?;
        // Always compare with the original capture, including in the lane:
        // a file added only by the first peer belongs to that peer.
        // On the first merge the difference walk already decoded them.
        if self.lane {
            self.originals = local.values(reader, &self.ids)?;
        }
        let mut risks = Vec::new();
        for ((serial, prior), now) in self.ids.drain(..).zip(old).zip(self.originals.drain(..)) {
            let Some(file) = now.filter(|f| f.kind != InodeKind::Directory) else {
                continue;
            };
            if prior.is_some_and(|p| p.kind == file.kind && p.content_root == file.content_root) {
                continue;
            }
            if self.lane {
                // No path walks under the writer. Refuse an unproven loss.
                self.loss = Some((serial, None));
                return Ok(());
            }
            risks.push((serial, file, prior.is_none()));
        }
        if risks.is_empty() {
            return Ok(());
        }
        let wanted = risks.iter().map(|r| r.0).collect();
        let mut paths = locate(reader, &local, &wanted, LOCATE_DIRECTORIES)?;
        for (serial, file, new) in risks {
            let path = paths.remove(&serial);
            if new && self.same_addition(&base, &local, &file, path.as_deref())? {
                self.adopted = true;
            } else {
                self.loss = Some((serial, path));
                break;
            }
        }
        Ok(())
    }

    /// Independent single-name creates at the same previously vacant path.
    /// Allow a new serial only with identical content and permissions. A
    /// different write time is expected. Never infer equality from a hash
    /// of a path, a missing lookup, or the presence of another hard link.
    fn same_addition(
        &self,
        base: &TreeTable,
        local: &TreeTable,
        file: &InodeValue,
        path: Option<&str>,
    ) -> ContentResult<bool> {
        let Some(path) = path else { return Ok(false) };
        let r = self.reader;
        if file.kind != InodeKind::RegularFile
            || file.namespace_ref_count != 1
            || base.at(r, path)?.is_some()
        {
            return Ok(false);
        }
        let Some(other) = self.after.at(r, path)? else {
            return Ok(false);
        };
        if local.value(r, other)?.is_some() || base.value(r, other)?.is_some() {
            return Ok(false);
        }
        let Some(kept) = self.after.value(r, other)? else {
            return Ok(false);
        };
        let mode_matches = match (file.metadata_root, kept.metadata_root) {
            (InodeMetadata::Inline(a), InodeMetadata::Inline(b)) => a.mode == b.mode,
            (a, b) => a == b,
        };
        Ok(kept.kind == file.kind
            && kept.namespace_ref_count == 1
            && kept.content_root == file.content_root
            && mode_matches)
    }
}
