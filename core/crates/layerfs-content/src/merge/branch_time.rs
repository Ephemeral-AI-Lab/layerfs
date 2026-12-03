//! Destination-relative file times for an explicit Branch merge.

use layerfs_telemetry::timer::{Active, TimingScope};

use super::plan::{
    build,
    codec::{put_entry, Cursor},
    spill::{Spill, SpillStack},
};
use crate::compare::{
    bytes::same_content,
    tree::{binding_changes, inode_differences, EntryFacts, TreeTable},
    DifferenceWork,
};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::tree::attribute::{portable_root, read_portable, AttributeReadWork};
use crate::filesystem::{FilesystemObjects, FilesystemRootId};
use crate::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use crate::object::{AuthenticatedObjects, FinalizedConsumer};
use crate::IndexedConstructionBacking;

/// The destination-relative result of stamping the merge.
pub struct BranchMergeTime {
    /// The result with the new times written into its inode table.
    pub root: FilesystemRootId,
    /// True when the destination gained file contents, even if their time already matched.
    pub content_changed: bool,
}

/// Stamps additions and content changes against the destination's visible root.
/// The operation changes only inode metadata, keeping live inode identities and
/// their shared timestamps. The reader also serves the current Save's objects.
pub fn stamp_branch_merge(
    reader: &dyn AuthenticatedObjects,
    consumer: &mut dyn FinalizedConsumer,
    before: FilesystemRootId,
    after: FilesystemRootId,
    time: (i64, u32),
    records: &mut dyn IndexedConstructionBacking,
    timing: &TimingScope<'_, Active>,
) -> ContentResult<BranchMergeTime> {
    if before == after {
        return Ok(BranchMergeTime {
            root: after,
            content_changed: false,
        });
    }
    let (before, result) = (
        TreeTable::open(reader, before)?,
        TreeTable::open(reader, after)?,
    );
    if before.root.scope() != result.root.scope() {
        return Err(ContentError::InvalidRecord("merge time scope"));
    }
    let spill = Spill::new(records);
    let mut objects = FilesystemObjects::new_with_accepted(reader, consumer, reader);
    let mut edit = Edit {
        reader,
        objects: &mut objects,
        timing,
        plan: build::Plan::new(&spill),
        spill: &spill,
        directories: SpillStack::new(&spill),
        time,
        content_changed: false,
    };
    inode_differences(
        reader,
        Some(&before),
        &result,
        &mut DifferenceWork::default(),
        |serial, old, new| {
            let Some(new) = new else { return Ok(()) };
            match new.kind {
                InodeKind::Directory => {
                    if let Some(old) = old.filter(|old| {
                        old.kind == InodeKind::Directory && old.content_root != new.content_root
                    }) {
                        edit.replaced_names(&before, &result, *old, *new)?;
                    }
                }
                InodeKind::RegularFile | InodeKind::Symlink => {
                    if let Some(old) = old.filter(|old| old.kind == new.kind) {
                        if edit.same_bytes(old, new)? {
                            // A changed name can have already made this serial newer.
                            if old.metadata_root != new.metadata_root
                                && !edit.plan.valued(serial)?
                            {
                                let prior = edit.metadata(old)?;
                                edit.set_time(
                                    serial,
                                    *new,
                                    (prior.mtime_seconds, prior.mtime_nanoseconds),
                                )?;
                            }
                            return Ok(());
                        }
                    }
                    edit.mark_changed(serial, *new)?;
                }
            }
            Ok(())
        },
    )?;
    while let Some(bytes) = edit.directories.pop(&spill)? {
        let mut row = Cursor(&bytes);
        let old = row.entry()?.value;
        let new = row.entry()?.value;
        row.end()?;
        edit.replaced_names(&before, &result, old, new)?;
    }
    let Edit {
        plan,
        content_changed,
        ..
    } = edit;
    let root = build::finish(&mut objects, after, result, plan, timing)?;
    Ok(BranchMergeTime {
        root,
        content_changed,
    })
}

struct Edit<'a, 'objects, 'records, 'spill> {
    reader: &'a dyn AuthenticatedObjects,
    objects: &'objects mut FilesystemObjects<'a>,
    timing: &'a TimingScope<'a, Active>,
    plan: build::Plan<'spill, 'records>,
    spill: &'spill Spill<'records>,
    directories: SpillStack,
    time: (i64, u32),
    content_changed: bool,
}

impl Edit<'_, '_, '_, '_> {
    fn same_bytes(&self, old: &InodeValue, new: &InodeValue) -> ContentResult<bool> {
        same_content(self.reader, old, new, u64::MAX, self.timing.child("bytes"))
    }

    fn metadata(
        &self,
        value: &InodeValue,
    ) -> ContentResult<crate::filesystem::tree::attribute::PortableMetadata> {
        read_portable(
            self.reader,
            value.metadata_root,
            value.kind,
            &mut AttributeReadWork::default(),
        )
    }

    fn mark_changed(&mut self, serial: u64, value: InodeValue) -> ContentResult<()> {
        self.content_changed = true;
        self.set_time(serial, value, self.time)
    }

    fn set_time(
        &mut self,
        serial: u64,
        mut value: InodeValue,
        time: (i64, u32),
    ) -> ContentResult<()> {
        let mut metadata = self.metadata(&value)?;
        if (metadata.mtime_seconds, metadata.mtime_nanoseconds) == time {
            return Ok(());
        }
        (metadata.mtime_seconds, metadata.mtime_nanoseconds) = time;
        value.metadata_root = match value.metadata_root {
            InodeMetadata::Inline(_) => InodeMetadata::Inline(metadata),
            InodeMetadata::Root(root) => InodeMetadata::Root(portable_root(
                self.reader,
                self.objects,
                value.kind,
                metadata,
                Some(root),
            )?),
        };
        self.plan.value(serial, value)
    }

    // A file can replace another file at a name without its own inode changing
    // (for example, rename over an existing source file). Compare those
    // bindings in windows, in addition to the changed inode records.
    fn replaced_names(
        &mut self,
        before: &TreeTable,
        after: &TreeTable,
        old: InodeValue,
        new: InodeValue,
    ) -> ContentResult<()> {
        const WINDOW: usize = 256;
        let mut left = Vec::new();
        let mut right = Vec::new();
        binding_changes(
            self.reader,
            Some(old.content_root),
            Some(new.content_root),
            &mut DifferenceWork::default(),
            |_, old, new| {
                if let (Some(old), Some(new)) = (old, new) {
                    left.push(old);
                    right.push(new);
                    if left.len() == WINDOW {
                        self.replacements(before, after, &left, &right)?;
                        left.clear();
                        right.clear();
                    }
                }
                Ok(())
            },
        )?;
        self.replacements(before, after, &left, &right)
    }

    fn replacements(
        &mut self,
        before: &TreeTable,
        after: &TreeTable,
        left: &[u64],
        right: &[u64],
    ) -> ContentResult<()> {
        if left.is_empty() {
            return Ok(());
        }
        let left_values = before.values(self.reader, left)?;
        let values = after.values(self.reader, right)?;
        for ((old, new), (&old_serial, &serial)) in left_values
            .into_iter()
            .zip(values)
            .zip(left.iter().zip(right))
        {
            let (Some(old), Some(new)) = (old, new) else {
                return Err(ContentError::InvalidRecord("merge time binding"));
            };
            if new.kind == InodeKind::Directory {
                if old.kind == InodeKind::Directory && old.content_root != new.content_root {
                    let mut row = Vec::new();
                    put_entry(
                        &mut row,
                        &EntryFacts {
                            serial: old_serial,
                            value: old,
                        },
                    );
                    put_entry(&mut row, &EntryFacts { serial, value: new });
                    self.directories.push(self.spill, row)?;
                }
            } else if !self.same_bytes(&old, &new)? {
                self.mark_changed(serial, new)?;
            }
        }
        Ok(())
    }
}
