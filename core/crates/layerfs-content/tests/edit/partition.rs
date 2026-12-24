//! Every edit keeps the pages that one split and one join per edit give.
//!
//! The root of an edited file follows from its base tree and the order of its
//! edits, so how the pages are held, shared or published while the edits run may
//! not move one page boundary. [`Plain`] is the partition rule on plain vectors:
//! nothing is shared, nothing is published early and nothing is bounded. Each
//! case compares its root with the edit's and walks the edited mapping, so a page
//! the edit left out would be missing.
use crate::support;
use layerfs_content::file::mapping::{
    build_streaming, decode_file_state, decode_node_with_context, emit_file_state, encode_node,
    ChildDescriptor, ExtentBuilder, ExtentNode, ExtentSlice, NodeSummary, MAX_ENTRIES,
};
use layerfs_content::{
    apply_edits, ConstructedFile, ConstructionPolicy, Edit, EditRequest, EditSource, ObjectId,
    ObjectRole,
};
use std::collections::BTreeSet;
use support::edit_runs::{Piece, Sparse};
use support::{disabled_scope, edits::Edits, MemoryStore};

/// A mapping subtree as nested vectors.
struct Plain {
    level: u8,
    bytes: u64,
    entries: Entries,
}
enum Entries {
    Extents(Vec<ExtentSlice>),
    Children(Vec<Plain>),
}
impl Plain {
    /// A stored subtree.
    fn load(store: &MemoryStore, id: ObjectId, root: bool) -> Self {
        let canonical = store.canonical(id).expect("stored page");
        match decode_node_with_context(canonical, root).expect("canonical page") {
            ExtentNode::Leaf { extents, .. } => Self::page(extents),
            ExtentNode::Branch { children, .. } => Self::above(
                children
                    .iter()
                    .map(|child| Self::load(store, child.child_object_id, false))
                    .collect(),
            ),
        }
    }
    fn page(extents: Vec<ExtentSlice>) -> Self {
        Self {
            level: 0,
            bytes: extents.iter().map(|e| u64::from(e.logical_length())).sum(),
            entries: Entries::Extents(extents),
        }
    }
    fn above(children: Vec<Plain>) -> Self {
        Self {
            level: children[0].level + 1,
            bytes: children.iter().map(|child| child.bytes).sum(),
            entries: Entries::Children(children),
        }
    }
    /// A full list of extents is cut into two halves below a new page.
    fn of_extents(mut extents: Vec<ExtentSlice>) -> Self {
        if extents.len() <= MAX_ENTRIES {
            return Self::page(extents);
        }
        let right = extents.split_off(extents.len() / 2);
        Self::above(vec![Self::page(extents), Self::page(right)])
    }
    /// One child stands for itself; a full list is cut as extents are.
    fn of_children(mut children: Vec<Plain>) -> Option<Self> {
        if children.len() <= 1 {
            return children.pop();
        }
        if children.len() <= MAX_ENTRIES {
            return Some(Self::above(children));
        }
        let right = children.split_off(children.len() / 2);
        Some(Self::above(vec![Self::above(children), Self::above(right)]))
    }
    fn children(self) -> Vec<Plain> {
        match self.entries {
            Entries::Children(children) => children,
            Entries::Extents(_) => panic!("a branch"),
        }
    }
    fn split(self, at: u64) -> (Option<Self>, Option<Self>) {
        if at == 0 {
            return (None, Some(self));
        }
        if at == self.bytes {
            return (Some(self), None);
        }
        let mut start = 0;
        match self.entries {
            Entries::Extents(extents) => {
                let (mut left, mut right) = (Vec::new(), Vec::new());
                for extent in extents {
                    let length = u64::from(extent.logical_length());
                    if start + length <= at {
                        left.push(extent);
                    } else if start >= at {
                        right.push(extent);
                    } else {
                        let (id, from) = (extent.payload_object_id(), extent.source_offset());
                        let kept = (at - start) as u32;
                        left.push(ExtentSlice::new(id, from, kept).unwrap());
                        let rest = extent.logical_length() - kept;
                        right.push(ExtentSlice::new(id, from + kept, rest).unwrap());
                    }
                    start += length;
                }
                (Some(Self::page(left)), Some(Self::page(right)))
            }
            Entries::Children(children) => {
                let (mut left, mut right) = (Vec::new(), Vec::new());
                let (mut lower, mut upper) = (None, None);
                for child in children {
                    let length = child.bytes;
                    if start + length < at {
                        left.push(child);
                    } else if start >= at {
                        right.push(child);
                    } else {
                        (lower, upper) = child.split(at - start);
                    }
                    start += length;
                }
                (
                    join(Self::of_children(left), lower),
                    join(upper, Self::of_children(right)),
                )
            }
        }
    }
    fn summary(&self, root: bool, pages: &mut BTreeSet<ObjectId>) -> NodeSummary {
        let mut covered = 0;
        let node = match &self.entries {
            Entries::Extents(extents) => ExtentNode::Leaf {
                subtree_logical_bytes: self.bytes,
                extents: extents.clone(),
            },
            Entries::Children(children) => {
                let mut end = 0;
                let children = children
                    .iter()
                    .map(|child| {
                        let summary = child.summary(false, pages);
                        end += summary.bytes;
                        covered += summary.extents;
                        ChildDescriptor {
                            cumulative_logical_end: end,
                            cumulative_extent_end: covered,
                            child_object_id: summary.id,
                        }
                    })
                    .collect();
                ExtentNode::Branch {
                    level: self.level,
                    subtree_logical_bytes: self.bytes,
                    subtree_extent_count: covered,
                    children,
                }
            }
        };
        let id = ObjectId::for_bytes(&encode_node(&node, root).expect("canonical page"));
        pages.insert(id);
        NodeSummary {
            id,
            bytes: self.bytes,
            extents: node.extent_count(),
            level: self.level,
        }
    }
}
fn join(left: Option<Plain>, right: Option<Plain>) -> Option<Plain> {
    let (left, right) = match (left, right) {
        (Some(left), Some(right)) => (left, right),
        (left, right) => return left.or(right),
    };
    if left.level > right.level {
        let mut rest = left.children();
        let last = rest.pop();
        let boundary = join(last, Some(right));
        return meet(Plain::of_children(rest), boundary);
    }
    if left.level < right.level {
        let mut rest = right.children();
        let first = rest.remove(0);
        let boundary = join(Some(left), Some(first));
        return meet(boundary, Plain::of_children(rest));
    }
    match (left.entries, right.entries) {
        (Entries::Extents(mut left), Entries::Extents(right)) => {
            for extent in right {
                let last = *left.last().unwrap();
                let follows = last.payload_object_id() == extent.payload_object_id()
                    && last.source_offset() + last.logical_length() == extent.source_offset();
                if follows {
                    let length = last.logical_length() + extent.logical_length();
                    let id = last.payload_object_id();
                    *left.last_mut().unwrap() =
                        ExtentSlice::new(id, last.source_offset(), length).unwrap();
                } else {
                    left.push(extent);
                }
            }
            Some(Plain::of_extents(left))
        }
        (Entries::Children(mut left), Entries::Children(right)) => {
            left.extend(right);
            Plain::of_children(left)
        }
        _ => panic!("one level"),
    }
}
/// Joins a boundary and the rest of its page, the lower of them as a child.
fn meet(left: Option<Plain>, right: Option<Plain>) -> Option<Plain> {
    let (left, right) = match (left, right) {
        (Some(left), Some(right)) => (left, right),
        (left, right) => return left.or(right),
    };
    if left.level + 1 == right.level {
        let mut children = right.children();
        children.insert(0, left);
        return Plain::of_children(children);
    }
    if right.level + 1 == left.level {
        let mut children = left.children();
        children.push(right);
        return Plain::of_children(children);
    }
    assert_eq!(left.level, right.level);
    join(Some(left), Some(right))
}

/// A fixed stream of numbers.
struct Numbers(u64);
impl Numbers {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }
    /// A number from `low` through `high`.
    fn within(&mut self, low: u64, high: u64) -> u64 {
        low + self.next() % (high - low + 1)
    }
}

/// A mapping of `count` extents whose payloads nothing here reads.
fn mapping(numbers: &mut Numbers, count: u64) -> (MemoryStore, ObjectId, u64) {
    let mut store = MemoryStore::new();
    let mut builder = ExtentBuilder::new(&ConstructionPolicy::frozen_default().capacities());
    for _ in 0..count {
        let id = ObjectId::for_bytes(&numbers.next().to_be_bytes());
        let length = numbers.within(8_192, 32_768) as u32;
        let extent = ExtentSlice::new(id, 0, length).unwrap();
        builder.push_extent(extent, &mut store).unwrap();
    }
    finish(builder, store)
}
/// A mapping of `count` whole chunks of zeroes.
fn zeroes(count: u64) -> (MemoryStore, ObjectId, u64) {
    let mut store = MemoryStore::new();
    let mut builder = ExtentBuilder::new(&ConstructionPolicy::frozen_default().capacities());
    builder
        .push_repeated_chunk(&[0; 32_768], count, &mut store)
        .unwrap();
    finish(builder, store)
}
fn finish(builder: ExtentBuilder, mut store: MemoryStore) -> (MemoryStore, ObjectId, u64) {
    let mapping = builder.finish(&mut store).unwrap().root.unwrap();
    let root = emit_file_state(&mut store, mapping).unwrap();
    (store, root, mapping.bytes)
}

/// Applies the edits and compares every page with the rule's.
fn check(
    store: &MemoryStore,
    root: ObjectId,
    edits: &Edits,
    source: &Sparse,
) -> (ConstructedFile, MemoryStore) {
    let policy = ConstructionPolicy::frozen_default();
    let mut output = MemoryStore::new();
    let result = disabled_scope(|scope| {
        let request = EditRequest {
            root,
            edits,
            source,
        };
        let capacities = policy.capacities();
        let scope = scope.child("partition");
        apply_edits(policy, &capacities, store, request, &mut output, scope)
    })
    .expect("edit");
    assert_eq!(result.logical_len, edits.final_len());

    let state = decode_file_state(store.canonical(root).unwrap()).unwrap();
    let mut plain = Some(Plain::load(store, state.mapping_root, true));
    let bytes = source.materialize();
    for (index, edit) in edits.edits().iter().enumerate() {
        let mut replacement = vec![0; edit.replacement_len() as usize];
        let read = bytes.read_at(index, 0, &mut replacement).unwrap();
        assert_eq!(read, replacement.len());
        let mut own = MemoryStore::new();
        let built = build_streaming(&policy.capacities(), &replacement[..], &mut own).unwrap();
        let own = built.root.map(|root| Plain::load(&own, root.id, true));
        let (left, tail) = plain.take().unwrap().split(edit.start());
        let right = tail.and_then(|tail| tail.split(edit.removed_len()).1);
        plain = join(join(left, own), right);
    }
    let mut pages = BTreeSet::new();
    let expected = plain.unwrap().summary(true, &mut pages);
    let mut state_only = MemoryStore::new();
    let expected = emit_file_state(&mut state_only, expected).unwrap();
    assert_eq!(result.root, expected, "the edit moved a page boundary");
    for page in &pages {
        assert!(
            output.canonical(*page).is_some() || store.canonical(*page).is_some(),
            "a page of the result was not emitted"
        );
    }
    let emitted = output
        .order()
        .iter()
        .filter(|(_, role)| matches!(role, ObjectRole::ExtentLeaf | ObjectRole::ExtentBranch));
    for (page, _) in emitted.clone() {
        assert!(pages.contains(page), "an emitted page is not in the result");
    }
    assert_eq!(emitted.count() as u64, result.counters.nodes_created);
    (result, output)
}

/// Bytes that no two edits share.
fn data(numbers: &mut Numbers, length: u64) -> Piece {
    let mut bytes = vec![0; length as usize];
    for block in bytes.chunks_mut(8) {
        block.copy_from_slice(&numbers.next().to_be_bytes()[..block.len()]);
    }
    Piece::Data(bytes)
}

/// About `count` edits in ascending order, a third of them close together. The
/// first one inserts, so no comparison asks for the payloads of the base.
fn script(numbers: &mut Numbers, length: u64, count: u64) -> (Edits, Sparse) {
    let from = numbers.within(0, length - 500_000);
    let mut starts = vec![0, length];
    for index in 0..count {
        starts.push(match index % 3 {
            0 => numbers.within(from, from + 500_000),
            1 => numbers.within(0, length / 4_096) * 4_096,
            _ => numbers.within(0, length),
        });
    }
    starts.sort_unstable();
    starts.dedup();
    let mut edits = Vec::new();
    let mut parts = Vec::new();
    // Where the next edit may start in the base, and what the edits added.
    let mut free = 0;
    let mut shift = 0_i64;
    for (index, start) in starts.iter().copied().enumerate() {
        let next = starts.get(index + 1).copied().unwrap_or(length);
        let room = next.saturating_sub(start);
        let small = numbers.within(1, 9_000);
        let (removed, added) = match numbers.within(0, 7) {
            _ if edits.is_empty() => (0, small),
            0 | 1 => (0, small),
            2 => (small.min(room), 0),
            3 => (numbers.within(0, room), small),
            4 => (0, numbers.within(1, 200_000)),
            _ => (4_096.min(room), 4_096.min(room)),
        };
        if start < free || start > length || removed + added == 0 {
            continue;
        }
        let at = start.checked_add_signed(shift).unwrap();
        edits.push(Edit::new(at, at + removed, added));
        parts.push(vec![match numbers.within(0, 9) {
            0 => Piece::Zero(added),
            _ => data(numbers, added),
        }]);
        shift += added as i64 - removed as i64;
        free = start + removed.max(1);
    }
    let source = Sparse {
        parts,
        ..Sparse::default()
    };
    (Edits::new(length, edits).unwrap(), source)
}

#[test]
fn random_edits_keep_every_page_of_small_and_tall_mappings() {
    for (seed, extents, count) in [
        (1, 70, 30),
        (2, 129, 200),
        (3, 1_000, 12),
        (4, 3_000, 900),
        (5, 20_000, 40),
        (6, 20_000, 2_500),
    ] {
        let mut numbers = Numbers(seed);
        let (store, base, length) = mapping(&mut numbers, extents);
        let (edits, source) = script(&mut numbers, length, count);
        let (result, _) = check(&store, base, &edits, &source);
        println!(
            "PARTITION seed={seed} edits={} root={} {:?}",
            edits.len(),
            result.root,
            result.counters
        );
    }
}

#[test]
fn repeated_pages_of_zeroes_survive_both_joins_and_a_later_split() {
    let page = MAX_ENTRIES as u64 * 32_768;
    let (store, root, length) = zeroes(1_024);
    // Three equal pages of one replacement and a cut just after them, then four
    // and a cut at the end of the file.
    for (added, at) in [(3 * page, 4 * page + 1), (4 * page, length + 4 * page - 1)] {
        let edits = Edits::new(
            length,
            vec![Edit::insert(page, added), Edit::overwrite(at, at + 1)],
        )
        .unwrap();
        let source = Sparse {
            parts: vec![vec![Piece::Zero(added)], vec![Piece::Data(vec![0x77])]],
            ..Sparse::default()
        };
        let (result, output) = check(&store, root, &edits, &source);
        let mut merged = store.merged_clone();
        merged.absorb(&output);
        let mut bytes = Vec::new();
        disabled_scope(|scope| {
            let around = at - 1..(at + 2).min(result.logical_len);
            let scope = scope.child("around");
            layerfs_content::read_range(&merged, result.root, around, &mut bytes, scope)
        })
        .unwrap();
        assert_eq!(bytes[..2], [0, 0x77]);
        assert!(bytes[2..].iter().all(|byte| *byte == 0));
    }
}

#[test]
fn a_long_replacement_publishes_its_inner_pages_while_it_is_scanned() {
    let mut numbers = Numbers(7);
    let (store, root, length) = mapping(&mut numbers, 1_000);
    let mut peaks = Vec::new();
    for added in [16 << 20, 64 << 20] {
        let at = length / 2;
        let edits = Edits::new(length, vec![Edit::new(at, at + 5, added)]).unwrap();
        let source = Sparse::one(vec![data(&mut numbers, added)]);
        let (result, output) = check(&store, root, &edits, &source);
        let roles = output.roles();
        let page = roles.iter().position(|r| *r == ObjectRole::ExtentLeaf);
        let chunk = roles.iter().rposition(|r| *r == ObjectRole::Chunk);
        assert!(page.unwrap() < chunk.unwrap(), "{added} bytes");
        peaks.push(result.counters.peak_deferred_bytes);
    }
    // Four times the bytes add entries of the pages above, not pages.
    assert!(peaks[1] < peaks[0] + 8 * 1_024, "{peaks:?}");
}

#[test]
fn held_pages_do_not_grow_with_the_edits() {
    let mut peaks = Vec::new();
    for extents in [60_000_u64, 240_000] {
        let mut numbers = Numbers(extents);
        let (store, root, length) = mapping(&mut numbers, extents);
        // One insertion in about every fortieth extent: each leaf page changes.
        let count = extents / 40;
        let every = length / count;
        let edits = (0..count).map(|index| Edit::insert(index * (every + 7), 7));
        let edits = Edits::new(length, edits.collect()).unwrap();
        let parts = (0..count).map(|_| vec![data(&mut numbers, 7)]).collect();
        let source = Sparse {
            parts,
            ..Sparse::default()
        };
        let (result, _) = check(&store, root, &edits, &source);
        println!("HELD extents={extents} edits={count} {:?}", result.counters);
        peaks.push(result.counters.peak_deferred_bytes);
    }
    // All the pages of the larger mapping are 12 MiB. The final ones are
    // published whenever another MiB is held.
    assert!(
        peaks.iter().all(|peak| *peak < 5 * 256 * 1_024),
        "{peaks:?}"
    );
}
