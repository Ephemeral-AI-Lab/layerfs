//! Metadata of a serial both sides changed, merged field by field (#352
//! F-052). A chmod on one side and a content edit on the other both change
//! the value's metadata (the edit moves the mtime), so a merge of the whole
//! metadata kept only the decided entry's and dropped the chmod. Mode and
//! mtime now merge three-way each: a field one side changed takes that
//! side's value, and a field both changed takes the decided entry's. Modes
//! changed differently on both sides of a decided file are a `mode`
//! conflict. Values are compared decoded, so #360's root and inline forms of
//! equal metadata are no change. When any side keeps its metadata as a tree,
//! every other attribute key merges the same way, key by key
//! ([`merge_attributes`], #1395); a key changed two ways on a decided file is
//! an `attribute` conflict.

use crate::compare::tree::same_inode;
use crate::error::ContentResult;
use crate::filesystem::tree::attribute::merge::{merge_attributes, merged_tree};
use crate::filesystem::tree::attribute::{
    portable_root, read_portable, AttributeReadWork, PortableMetadata,
};
use crate::merge::decide::entries::OURS;
use crate::merge::serial::walk::Ctx;
use crate::merge::{Conflict, ConflictKind};
use crate::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};

/// The value one field takes: one side's change, else the decided entry's.
fn field<T: PartialEq>(base: T, from: T, into: T, decided: T) -> T {
    if from == base {
        into
    } else if into == base {
        from
    } else {
        decided
    }
}

impl Ctx<'_, '_> {
    /// The metadata a serial gets from base `b`, `from`'s `f` and `into`'s
    /// `i`, when the decision gave it `value`.
    pub(crate) fn merged_metadata(
        &mut self,
        [b, f, i]: [InodeValue; 3],
        value: InodeValue,
        path: Option<&str>,
    ) -> ContentResult<InodeMetadata> {
        // Ours, then theirs, whichever side the merge walks: logically
        // equal metadata keeps one stored form.
        let (o, t) = if self.from == OURS { (f, i) } else { (i, f) };
        if self.same_metadata(o, b)? {
            return Ok(t.metadata_root);
        }
        if self.same_metadata(t, b)? {
            return Ok(o.metadata_root);
        }
        if [b, f, i, value]
            .iter()
            .any(|side| side.metadata_root.root().is_some())
        {
            return self.merged_trees([b, o, t, value], path);
        }
        // Inline rows on every side: mode and mtime are all they hold.
        let reader = self.reader;
        let read = |value: InodeValue| {
            read_portable(
                reader,
                value.metadata_root,
                value.kind,
                &mut AttributeReadWork::default(),
            )
        };
        let (pb, pf, pi, pv) = (read(b)?, read(f)?, read(i)?, read(value)?);
        let time = |p: PortableMetadata| (p.mtime_seconds, p.mtime_nanoseconds);
        let (mtime_seconds, mtime_nanoseconds) = field(time(pb), time(pf), time(pi), time(pv));
        let merged = PortableMetadata {
            mode: field(pb.mode, pf.mode, pi.mode, pv.mode),
            mtime_seconds,
            mtime_nanoseconds,
        };
        let modes_differ = pf.mode != pb.mode && pi.mode != pb.mode && pf.mode != pi.mode;
        if let (true, Some(path)) = (modes_differ, path) {
            if value.kind != InodeKind::Directory {
                self.decider.conflicts.push(Conflict {
                    path: path.to_owned(),
                    kind: ConflictKind::Mode,
                    hunks: Vec::new(),
                });
            }
        }
        // A stored form that already holds the merged fields is kept.
        let (po, pt) = if self.from == OURS {
            (pf, pi)
        } else {
            (pi, pf)
        };
        for (side, portable) in [(value, pv), (o, po), (t, pt)] {
            if portable == merged {
                return Ok(side.metadata_root);
            }
        }
        Ok(InodeMetadata::Inline(merged))
    }

    /// [`Self::merged_metadata`] of base `b`, ours `o`, theirs `t` and the
    /// decided `value` when any keeps its metadata as a tree (#1395): mode
    /// and mtime merge as above, and every other key with them, read in one
    /// walk of the trees ([`merge_attributes`]).
    #[inline(never)]
    fn merged_trees(
        &mut self,
        [b, o, t, value]: [InodeValue; 4],
        path: Option<&str>,
    ) -> ContentResult<InodeMetadata> {
        let sides = [b, o, t, value];
        let merge = merge_attributes(
            self.reader,
            sides.map(|side| side.metadata_root),
            sides.map(|side| side.kind),
        )?;
        let [pb, po, pt, pv] = merge.portable;
        let time = |p: PortableMetadata| (p.mtime_seconds, p.mtime_nanoseconds);
        let (mtime_seconds, mtime_nanoseconds) = field(time(pb), time(po), time(pt), time(pv));
        let merged = PortableMetadata {
            mode: field(pb.mode, po.mode, pt.mode, pv.mode),
            mtime_seconds,
            mtime_nanoseconds,
        };
        let modes_differ = po.mode != pb.mode && pt.mode != pb.mode && po.mode != pt.mode;
        if let (Some(path), false) = (path, value.kind == InodeKind::Directory) {
            for (conflicted, kind) in [
                (modes_differ, ConflictKind::Mode),
                (merge.conflicted, ConflictKind::Attribute),
            ] {
                if conflicted {
                    self.decider.conflicts.push(Conflict {
                        path: path.to_owned(),
                        kind,
                        hunks: Vec::new(),
                    });
                }
            }
        }
        // A stored form that already holds the merged fields and keys is
        // kept; else an inline row when it can hold them, else one tree.
        let [ours, theirs, decided] = merge.matches;
        for (side, portable, matches) in [(value, pv, decided), (o, po, ours), (t, pt, theirs)] {
            if portable == merged && matches {
                return Ok(side.metadata_root);
            }
        }
        if let (false, InodeMetadata::Inline(_)) = (merge.kept, value.metadata_root) {
            return Ok(InodeMetadata::Inline(merged));
        }
        let root = if merge.other {
            merged_tree(self.reader, self.objects, merge, value.kind, merged)?
        } else {
            portable_root(self.reader, self.objects, value.kind, merged, None)?
        };
        Ok(InodeMetadata::Root(root))
    }

    /// True when two folders' metadata are the same but for their times, which
    /// every change of a name in one of them moves.
    pub(crate) fn same_but_time(&self, a: InodeValue, b: InodeValue) -> ContentResult<bool> {
        match (a.metadata_root, b.metadata_root) {
            (InodeMetadata::Inline(a), InodeMetadata::Inline(b)) => Ok(a.mode == b.mode),
            _ => self.same_metadata(a, b),
        }
    }

    /// True when `a`'s metadata is `b`'s by value: #360's root and inline
    /// forms of equal metadata differ in bytes but are no change, as
    /// `inode_changes` already judges them (`same_inode`).
    pub(super) fn same_metadata(&self, a: InodeValue, b: InodeValue) -> ContentResult<bool> {
        if a.metadata_root == b.metadata_root {
            return Ok(true);
        }
        let a = InodeValue {
            metadata_root: a.metadata_root,
            ..b
        };
        same_inode(self.reader, &a, &b, &mut AttributeReadWork::default())
    }
}
