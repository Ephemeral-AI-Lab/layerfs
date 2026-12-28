//! Random metadata objects, stored whole and as deltas against each other, are
//! marked exactly as a simple model of the rule marks them (#1601).
#![cfg(any(target_os = "macos", target_os = "linux"))]

use super::delta_base_children::{
    file_inode_value, fork, initialize, pooled_inode_leaf_object, whole_file,
};
use crate::support;
use layerfs_content::{
    file::mapping::{self, ExtentNode, ExtentSlice, FileState},
    inode_leaf::InodeLeafRow,
    FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::{
    encoding::{codec::CompressionWorkspace, encode_full, pool},
    location::{InodeValueRow, ObjectLocation, PackDomain},
    pack::{assemble, build_group, PackLane},
    port::{PackPersistence, Publication, PublishedPack, Reserve},
    save::SaveProfile,
    Storage, StorageCapacities,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use support::branch_id;
use support::doctor::Fixture;

fn chunk_obj(f: &Fixture, bytes: &[u8]) -> FinalizedObject {
    f.put(
        ObjectRole::Chunk,
        mapping::encode_chunk_object(bytes).unwrap(),
    )
}

fn program_full(canonical: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + canonical.len());
    out.push(0);
    out.extend_from_slice(canonical);
    out
}

fn program_delta(base_id: ObjectId, base_canonical: &[u8], target_canonical: &[u8]) -> Vec<u8> {
    pool::delta::build(
        base_id,
        base_canonical,
        target_canonical,
        &mut usize::MAX.clone(),
    )
    .unwrap()
    .expect("program page must delta-encode against base")
}

/// The rule, one object at a time: a root is reached logically; a logically
/// reached object reaches its children logically; any reached object reaches
/// its delta base as a base. Returns every reached object, and those reached
/// as a base alone.
fn reference_mark(
    roots: &[ObjectId],
    logical_edges: &BTreeMap<ObjectId, Vec<ObjectId>>,
    base_edges: &BTreeMap<ObjectId, ObjectId>,
) -> (BTreeSet<ObjectId>, BTreeSet<ObjectId>) {
    let mut logical = BTreeSet::new();
    let mut base = BTreeSet::new();
    let mut queue: VecDeque<(ObjectId, bool)> = VecDeque::new();
    for &r in roots {
        if logical.insert(r) {
            queue.push_back((r, true));
        }
    }
    while let Some((id, is_logical)) = queue.pop_front() {
        if let Some(&b) = base_edges.get(&id) {
            if base.insert(b) && !logical.contains(&b) {
                queue.push_back((b, false));
            }
        }
        if is_logical {
            if let Some(children) = logical_edges.get(&id) {
                for &c in children {
                    if logical.insert(c) {
                        queue.push_back((c, true));
                    }
                }
            }
        }
    }
    let all: BTreeSet<ObjectId> = logical.union(&base).copied().collect();
    let base_only: BTreeSet<ObjectId> = base.difference(&logical).copied().collect();
    (all, base_only)
}

#[derive(Clone)]
struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
    fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }
}

#[test]
fn random_delta_trees_are_marked_as_a_simple_model_marks_them() {
    let seed: u64 = 0x2026_1228_1601_cafe;
    let mut rng = Rng(seed);

    for trial in 0..30u64 {
        let f = Fixture::new();
        let mut logical_edges: BTreeMap<ObjectId, Vec<ObjectId>> = BTreeMap::new();
        let mut base_edges: BTreeMap<ObjectId, ObjectId> = BTreeMap::new();

        // Create a pool of shared files + per-leaf unique files
        let shared_count = 14 + rng.usize(4);
        let shared_files: Vec<ObjectId> = (0..shared_count)
            .map(|i| whole_file(&f, format!("t{trial}-s{i}").as_bytes()).id())
            .collect();

        // Build 4..9 pooled InodeLeaves forming random delta trees (max depth <= 4)
        let leaf_count = 4 + rng.usize(6);
        let first_ord = f
            .handles
            .storage
            .reserve(Reserve {
                packs: 0,
                ordinals: shared_count + leaf_count,
            })
            .unwrap()
            .first_ordinal;
        let shared_ords: Vec<u32> = (0..shared_count as u32).map(|i| first_ord + i).collect();

        let mut leaves: Vec<(FinalizedObject, Vec<u8>, u8, ObjectId)> = Vec::new();
        let mut all_values: Vec<InodeValueRow> = shared_ords
            .iter()
            .zip(&shared_files)
            .map(|(&ord, &c)| InodeValueRow {
                ordinal: ord,
                value: file_inode_value(c),
            })
            .collect();
        let same_pack = trial % 3 == 0;
        let mut same_pack_records: Vec<(FinalizedObject, Vec<u8>)> = Vec::new();

        for idx in 0..leaf_count {
            let unique_bytes = format!("t{trial}-leaf-{idx}-unique").into_bytes();
            let unique_content = whole_file(&f, &unique_bytes).id();
            let unique_ord = first_ord + (shared_count + idx) as u32;
            let mut rows: Vec<InodeLeafRow> = shared_files
                .iter()
                .enumerate()
                .map(|(i, &c)| InodeLeafRow {
                    serial: i as u64 + 1,
                    value: file_inode_value(c),
                })
                .collect();
            rows.push(InodeLeafRow {
                serial: shared_count as u64 + 1,
                value: file_inode_value(unique_content),
            });
            let mut ords = shared_ords.clone();
            ords.push(unique_ord);
            let (leaf_obj, leaf_body) = pooled_inode_leaf_object(rows, &ords);

            let mut children = shared_files.clone();
            children.push(unique_content);
            logical_edges.insert(leaf_obj.id(), children);

            // Pick a delta base from existing leaves with depth < 4, or store FULL
            let eligible: Vec<usize> = leaves
                .iter()
                .enumerate()
                .filter(|(_, (_, _, d, _))| *d < 4)
                .map(|(i, _)| i)
                .collect();
            let (record_bytes, depth) = if !eligible.is_empty() && (idx > 0 && rng.bool()) {
                let b_idx = eligible[rng.usize(eligible.len())];
                let (ref base_obj, ref base_body, base_depth, _) = leaves[b_idx];
                base_edges.insert(leaf_obj.id(), base_obj.id());
                let delta = pool::delta::build(
                    base_obj.id(),
                    base_body,
                    &leaf_body,
                    &mut usize::MAX.clone(),
                )
                .unwrap()
                .expect("delta");
                (delta, base_depth + 1)
            } else {
                (pool::leaf::encode_full(&leaf_body).unwrap(), 0)
            };

            if same_pack {
                all_values.push(InodeValueRow {
                    ordinal: unique_ord,
                    value: file_inode_value(unique_content),
                });
                same_pack_records.push((leaf_obj.clone(), record_bytes));
            } else {
                let mut vals = Vec::new();
                if idx == 0 {
                    vals.extend(all_values.iter().copied());
                }
                vals.push(InodeValueRow {
                    ordinal: unique_ord,
                    value: file_inode_value(unique_content),
                });
                f.record(&leaf_obj, PackLane::Ordinary, record_bytes, vals);
            }
            leaves.push((leaf_obj, leaf_body, depth, unique_content));
        }

        // Also build 2..4 program-page ExtentLeaves with random deltas
        let chunk_shared: Vec<ObjectId> = (0..10)
            .map(|i| chunk_obj(&f, format!("t{trial}-c{i}").as_bytes()).id())
            .collect();
        let ext_count = 2 + rng.usize(3);
        let mut extents: Vec<(FinalizedObject, u8)> = Vec::new();
        for idx in 0..ext_count {
            let unique_chunk = chunk_obj(&f, format!("t{trial}-ec-{idx}").as_bytes()).id();
            let mut slices: Vec<ExtentSlice> = chunk_shared
                .iter()
                .map(|&c| ExtentSlice::new(c, 0, 4).unwrap())
                .collect();
            slices.push(ExtentSlice::new(unique_chunk, 0, 4).unwrap());
            let canonical = mapping::encode_node(
                &ExtentNode::Leaf {
                    subtree_logical_bytes: (slices.len() * 4) as u64,
                    extents: slices,
                },
                true,
            )
            .unwrap();
            let obj = FinalizedObject::new(ObjectRole::ExtentLeaf, canonical).unwrap();
            let mut children = chunk_shared.clone();
            children.push(unique_chunk);
            logical_edges.insert(obj.id(), children);

            let (rec, depth) = if !extents.is_empty() && rng.bool() {
                let b_idx = rng.usize(extents.len());
                let (ref base_obj, base_depth) = extents[b_idx];
                if base_depth < 4 {
                    base_edges.insert(obj.id(), base_obj.id());
                    (
                        program_delta(base_obj.id(), base_obj.canonical(), obj.canonical()),
                        base_depth + 1,
                    )
                } else {
                    (program_full(obj.canonical()), 0)
                }
            } else {
                (program_full(obj.canonical()), 0)
            };
            if same_pack {
                same_pack_records.push((obj.clone(), rec));
            } else {
                f.record(&obj, PackLane::Ordinary, rec, vec![]);
            }
            extents.push((obj, depth));
        }

        // Optionally wrap some leaves behind FileState wrappers so promotion happens
        // across waves (at depth 1 or 2) in either direction
        let mut candidates: Vec<ObjectId> = leaves.iter().map(|(o, ..)| o.id()).collect();
        candidates.extend(extents.iter().map(|(o, _)| o.id()));

        let mut seen_ids: BTreeSet<ObjectId> = BTreeSet::new();
        for (o, _) in &same_pack_records {
            seen_ids.insert(o.id());
        }
        let mut wrapper_roots = Vec::new();
        let mut late_roots = Vec::new();
        let wrap_count = 1 + rng.usize(3);
        for w_idx in 0..wrap_count {
            let late = late_roots.len();
            // Half the time a delta base two references away from its root, with
            // the object stored against it a root itself: reached as a base
            // first, and logically only waves later.
            let against = rng.usize(base_edges.len().max(1));
            let pair = base_edges.iter().nth(against).map(|(&o, &b)| (o, b));
            let (target, hops) = match pair.filter(|_| rng.bool()) {
                Some((dependent, base)) => {
                    late_roots.push(dependent);
                    (base, 2)
                }
                None => (candidates[rng.usize(candidates.len())], 1 + rng.usize(2)),
            };
            let mut cur = target;
            for hop in 0..hops {
                let w = FinalizedObject::new(
                    ObjectRole::FileState,
                    mapping::encode_file_state(FileState {
                        logical_len: (w_idx * 10 + hop + 1) as u64,
                        extent_count: 1,
                        tree_level: 0,
                        profile_id: mapping::profile_id(),
                        mapping_root: cur,
                    })
                    .unwrap(),
                )
                .unwrap();
                logical_edges.insert(w.id(), vec![cur]);
                if same_pack {
                    if seen_ids.insert(w.id()) {
                        let capacities = StorageCapacities::from_policy(f.policy).unwrap();
                        let rec = encode_full(
                            w.canonical(),
                            ObjectRole::FileState,
                            &capacities,
                            &mut CompressionWorkspace::new().unwrap(),
                            &mut SaveProfile::default(),
                        )
                        .unwrap()
                        .record;
                        same_pack_records.push((w.clone(), rec));
                    }
                } else {
                    f.put(ObjectRole::FileState, w.canonical().to_vec());
                }
                cur = w.id();
            }
            wrapper_roots.push(cur);
            if late_roots.len() > late {
                late_roots.push(cur);
            }
        }

        if same_pack {
            // Shuffle record order inside the single pack in both directions
            if trial % 2 == 0 {
                same_pack_records.reverse();
            }
            let recs: Vec<Vec<u8>> = same_pack_records.iter().map(|(_, r)| r.clone()).collect();
            let body = assemble(
                PackLane::Ordinary,
                &[build_group(PackLane::Ordinary, &recs, None).unwrap()],
            )
            .unwrap();
            let pack = f
                .handles
                .storage
                .reserve(Reserve {
                    packs: 1,
                    ordinals: 0,
                })
                .unwrap()
                .first_pack_id;
            f.handles
                .storage
                .publish(&Publication {
                    packs: vec![PublishedPack::seal(
                        pack,
                        PackDomain::for_lane(PackLane::Ordinary),
                        Arc::new(body),
                    )],
                    objects: same_pack_records
                        .iter()
                        .enumerate()
                        .map(|(record_number, (object, _))| ObjectLocation {
                            object_id: object.id(),
                            role: object.role(),
                            canonical_length: object.canonical_len(),
                            pack_id: pack,
                            group_number: 0,
                            record_number,
                            base: None,
                        })
                        .collect(),
                    inode_values: all_values,
                    ..Publication::default()
                })
                .unwrap();
        }

        // Then 1 to 3 roots from the leaves, extents and wrappers.
        let mut chosen_roots: Vec<ObjectId> = late_roots;
        let root_count = 1 + rng.usize(3);
        for _ in 0..root_count {
            let pick = if rng.bool() && !wrapper_roots.is_empty() {
                wrapper_roots[rng.usize(wrapper_roots.len())]
            } else {
                candidates[rng.usize(candidates.len())]
            };
            chosen_roots.push(pick);
        }
        for (i, &r) in chosen_roots.iter().enumerate() {
            let tag = (i + 1) as u8;
            let s = initialize(&f.handles, tag, r);
            fork(&f.handles, s.id, branch_id(tag), tag);
        }

        let (expected_kept, expected_base_only) =
            reference_mark(&chosen_roots, &logical_edges, &base_edges);

        let mark = f.handles.history.mark().unwrap();
        let actual_kept: BTreeSet<ObjectId> = mark.objects().objects().iter().copied().collect();
        let actual_base_only: BTreeSet<ObjectId> = mark
            .objects()
            .waste()
            .delta_base_references()
            .iter()
            .copied()
            .collect();
        assert_eq!(
            actual_kept, expected_kept,
            "seed {seed:#x} trial {trial} (same_pack={same_pack}) kept set mismatch"
        );
        assert_eq!(
            actual_base_only, expected_base_only,
            "seed {seed:#x} trial {trial} (same_pack={same_pack}) delta-base-only set mismatch"
        );

        // Every kept object still decodes: no base of a kept chain is missing.
        let storage = Storage::new(f.handles.storage.clone()).unwrap();
        let reader = storage.reader().unwrap();
        for &id in &expected_kept {
            reader.read_objects(&[id]).unwrap();
        }
    }
}
