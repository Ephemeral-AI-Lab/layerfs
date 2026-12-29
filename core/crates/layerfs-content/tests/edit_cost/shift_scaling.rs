//! Issue #316: one middle insert or delete of 4 KiB reuses the untouched
//! subtrees, whatever the file size.
//!
//! Drives the same public entry point the Workspace Commit uses
//! (`apply_indexed_edits_view` over a retained `FileView`) with the shared
//! in-memory helpers, and counts what the provider was asked for and what the
//! consumer was handed. The bounds follow the height of the mapping only.

use crate::support;

use std::collections::{BTreeMap, BTreeSet};

use layerfs_content::file::mapping::{
    chunk_canonical_len, decode_file_state, decode_node_with_context, encode_chunk_object,
    ExtentNode, ExtentSlice,
};
use layerfs_content::file::{apply_indexed_edits_view, IndexedEditRequest, IndexedEditSource};
use layerfs_content::{
    ConstructionPolicy, ContentResult, Edit, FileRun, FileView, ObjectId, ObjectRole,
};
use support::edit_runs::Counted;
use support::{build_file, disabled_scope, edits::Edits, noise, read_back, MemoryStore};

const EDIT_BYTES: u64 = 4096;

/// One replacement held in memory.
struct Inserted(Vec<u8>);

impl IndexedEditSource for Inserted {
    fn replacement_len(&self, index: usize) -> ContentResult<u64> {
        assert_eq!(index, 0, "one edit only");
        Ok(self.0.len() as u64)
    }

    fn read_run_at(&self, index: usize, offset: u64, output: &mut [u8]) -> ContentResult<FileRun> {
        assert_eq!(index, 0, "one edit only");
        let from = offset as usize;
        if from >= self.0.len() {
            return Ok(FileRun::End);
        }
        let count = output.len().min(self.0.len() - from);
        output[..count].copy_from_slice(&self.0[from..from + count]);
        Ok(FileRun::Data(count))
    }
}

/// Decoded mapping of one chunked file, in logical order.
#[derive(Default)]
struct Shape {
    level: u8,
    pages: usize,
    /// Identity, first byte and end of each leaf page.
    leaves: Vec<(ObjectId, u64, u64)>,
    extents: Vec<(u64, ExtentSlice)>,
}

fn shape(store: &MemoryStore, root: ObjectId) -> Shape {
    let state = decode_file_state(store.canonical(root).unwrap()).expect("chunked file state");
    let mut shape = Shape {
        level: state.tree_level,
        ..Shape::default()
    };
    let covered = walk(store, state.mapping_root, true, 0, &mut shape);
    assert_eq!(covered, state.logical_len, "the walk covers the file");
    assert_eq!(shape.extents.len() as u64, state.extent_count);
    shape
}

fn walk(store: &MemoryStore, id: ObjectId, root: bool, origin: u64, shape: &mut Shape) -> u64 {
    let canonical = store.canonical(id).expect("reachable object is held");
    let node = decode_node_with_context(canonical, root).expect("canonical page");
    shape.pages += 1;
    match node {
        ExtentNode::Leaf { extents, .. } => {
            let mut at = origin;
            for extent in extents {
                shape.extents.push((at, extent));
                at += u64::from(extent.logical_length());
            }
            shape.leaves.push((id, origin, at));
            at - origin
        }
        ExtentNode::Branch { children, .. } => {
            let mut prior = 0_u64;
            for child in children {
                let covered = walk(store, child.child_object_id, false, origin + prior, shape);
                assert_eq!(covered, child.cumulative_logical_end - prior);
                prior = child.cumulative_logical_end;
            }
            prior
        }
    }
}

fn case(bytes: &[u8], store: &MemoryStore, root: ObjectId, base: &Shape, edit: Edit) {
    let source = Inserted(noise(edit.replacement_len() as usize));
    let edits = Edits::new(bytes.len() as u64, vec![edit]).expect("valid edit");
    let reader = Counted::new(store);
    let view = disabled_scope(|scope| FileView::open(&reader, root, scope.child("retained-view")))
        .expect("view");
    let policy = ConstructionPolicy::frozen_default();
    let mut output = MemoryStore::new();
    let result = disabled_scope(|scope| {
        apply_indexed_edits_view(
            policy,
            &policy.capacities(),
            &reader,
            IndexedEditRequest {
                view: &view,
                edits: &edits,
                source: &source,
            },
            &mut output,
            scope.child("indexed-edit"),
        )
    })
    .expect("edit succeeds");
    assert_eq!(result.logical_len, edits.final_len());

    let count = |roles: &[ObjectRole], role| roles.iter().filter(|seen| **seen == role).count();
    let stored: BTreeMap<ObjectId, ObjectRole> = store.order().iter().copied().collect();
    let read: Vec<ObjectRole> = reader
        .requests
        .borrow()
        .iter()
        .map(|id| stored[id])
        .collect();
    let emitted = output.roles();
    let pages = |roles: &[ObjectRole]| {
        count(roles, ObjectRole::ExtentLeaf) + count(roles, ObjectRole::ExtentBranch)
    };
    let bound = 4 * (usize::from(base.level) + 1) + 2;
    assert!(
        base.pages > 2 * bound,
        "{} pages are too few to tell the height from the file",
        base.pages
    );
    assert_eq!(
        count(&read, ObjectRole::Chunk),
        0,
        "no base chunk payload is read"
    );
    assert!(
        count(&emitted, ObjectRole::Chunk) <= 1,
        "at most the inserted bytes become a chunk"
    );
    assert!(
        pages(&emitted) <= bound,
        "emitted mapping pages follow the height, not the file"
    );
    assert!(
        pages(&read) <= bound,
        "base mapping reads follow the height, not the file"
    );

    let mut both = store.merged_clone();
    both.absorb(&output);
    // The join always merges each half of the split leaf with its neighbour,
    // which is at most two rebuilt leaves on either side of the edit; every
    // other leaf keeps its identity.
    let after = shape(&both, result.root);
    let kept: BTreeSet<ObjectId> = base.leaves.iter().map(|(id, ..)| *id).collect();
    let (from, to) = (edit.start(), edit.start() + edit.replacement_len());
    let right = after.leaves.iter().filter(|(_, start, _)| *start >= to);
    assert!(right.clone().count() > 0);
    assert!(
        right.filter(|(id, ..)| !kept.contains(id)).count() <= 2,
        "leaves to the right of the edit keep their stored identity"
    );
    let left = after.leaves.iter().filter(|(_, _, end)| *end <= from);
    assert!(
        left.filter(|(id, ..)| !kept.contains(id)).count() <= 2,
        "leaves to the left of the edit keep their stored identity"
    );

    let mut expected = bytes.to_vec();
    expected.splice(edit.start() as usize..edit.end() as usize, source.0);
    assert!(
        read_back(&both, result.root).expect("readback") == expected,
        "wrong bytes"
    );
}

#[test]
fn a_shift_of_the_bytes_behind_an_edit_keeps_the_leaves_of_both_sides() {
    let bytes = noise(64 * 1024 * 1024);
    let (store, built) = build_file(&bytes);
    let base = shape(&store, built.root);
    let distinct: BTreeSet<ObjectId> = base
        .extents
        .iter()
        .map(|(_, extent)| extent.payload_object_id())
        .collect();
    assert_eq!(
        distinct.len(),
        base.extents.len(),
        "every base chunk is distinct, so identity reuse is not an accident of repeats"
    );
    let middle = bytes.len() as u64 / 2;
    // A chunk's identity is the public canonical encoding of its raw bytes.
    let covering = base.extents.partition_point(|(start, _)| *start <= middle) - 1;
    for (start, extent) in &base.extents[covering..covering + 2] {
        let length = extent.logical_length() as usize;
        let raw = &bytes[*start as usize..*start as usize + length];
        let id = ObjectId::for_bytes(&encode_chunk_object(raw).expect("chunk encoding"));
        assert_eq!(id, extent.payload_object_id());
        let stored = store.canonical(id).expect("chunk bytes");
        assert_eq!(stored.len(), chunk_canonical_len(length));
    }
    for edit in [
        Edit::insert(middle, EDIT_BYTES),
        Edit::delete(middle, middle + EDIT_BYTES),
        Edit::insert(0, EDIT_BYTES),
    ] {
        case(&bytes, &store, built.root, &base, edit);
    }
}
