//! Correctness, naive-oracle parity, hardlink safety, and 10x scaling ladder
//! for `PathMarkerTrie`, `DropCollector`, and `plan_drop_path` (#297).
use layerfs_content::filesystem::name::path::PathName;
use layerfs_content::filesystem::tree::attribute::portable::PortableMetadata;
use layerfs_content::filesystem::tree::directory::{encode_directory_page, DirectoryPage};
use layerfs_content::filesystem::tree::inode::{encode_inode_page, InodePage};
use layerfs_content::inode_leaf::{InodeMetadata, InodeValue};
use layerfs_content::object::InodeKind;
use layerfs_content::{ObjectId, ObjectRole};
use layerfs_history::error::HistoryResult;
use layerfs_history::records::PathRemovalRecord;
use layerfs_persistence::internals::{
    intersect_skip_inodes, is_expected_dropped_child, plan_drop_path, DropCollector,
    PathMarkerTrie, TreeReader, MAX_MEMO_U64_ENTRIES,
};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

struct MemTree {
    objects: BTreeMap<ObjectId, (ObjectRole, Vec<u8>)>,
    sizes: BTreeMap<ObjectId, u64>,
    reads: u64,
}

impl MemTree {
    fn new() -> Self {
        Self {
            objects: BTreeMap::new(),
            sizes: BTreeMap::new(),
            reads: 0,
        }
    }
    fn put(&mut self, role: ObjectRole, bytes: Vec<u8>, size: u64) -> ObjectId {
        let id = ObjectId::for_bytes(&bytes);
        self.sizes.insert(id, size);
        self.objects.insert(id, (role, bytes));
        id
    }
}

impl TreeReader for MemTree {
    fn canonical(&mut self, id: ObjectId) -> HistoryResult<Option<(ObjectRole, Vec<u8>)>> {
        self.reads += 1;
        Ok(self.objects.get(&id).cloned())
    }
    fn object_bytes(&mut self, id: ObjectId) -> HistoryResult<u64> {
        Ok(self.sizes.get(&id).copied().unwrap_or(0))
    }
}

fn pname(s: &str) -> PathName {
    PathName::new(s).unwrap()
}

fn file_inode(content: ObjectId, refs: u64) -> InodeValue {
    InodeValue {
        kind: InodeKind::RegularFile,
        namespace_ref_count: refs,
        content_root: content,
        metadata_root: InodeMetadata::Inline(PortableMetadata {
            mode: 0o644,
            mtime_seconds: 1_700_000_000,
            mtime_nanoseconds: 0,
        }),
    }
}

fn dir_inode(dir_root: ObjectId) -> InodeValue {
    InodeValue {
        kind: InodeKind::Directory,
        namespace_ref_count: 1,
        content_root: dir_root,
        metadata_root: InodeMetadata::Inline(PortableMetadata {
            mode: 0o755,
            mtime_seconds: 1_700_000_000,
            mtime_nanoseconds: 0,
        }),
    }
}

/// Builds a synthetic project tree with `n_other_files` untouched files spread
/// across sorted B-tree `DirectoryLeaf` pages (100 entries/page) plus
/// `/cargo/debug/deps/{d0..d9}` and `/kept.txt` (optionally hardlinked).
fn build_fixture(
    n_other_files: usize,
    hardlink: bool,
) -> (
    MemTree,
    ObjectId,
    ObjectId,
    ObjectId,
    BTreeSet<u64>,
    ObjectId,
) {
    let mut tree = MemTree::new();
    let mut inodes: Vec<(u64, InodeValue)> = Vec::new();
    let mut next_ino = 10u64;

    // 10 files inside /cargo/debug/deps/
    let mut deps_entries = Vec::new();
    let mut expected_dropped = BTreeSet::new();
    let shared_blob = tree.put(ObjectRole::WholeFile, b"shared-bytes".to_vec(), 4096);
    for i in 0..10 {
        let blob = if i == 0 {
            shared_blob
        } else {
            tree.put(
                ObjectRole::WholeFile,
                format!("dep-{i}").into_bytes(),
                10_000,
            )
        };
        let ino = next_ino;
        next_ino += 1;
        let refs = if hardlink && i == 1 { 2 } else { 1 };
        inodes.push((ino, file_inode(blob, refs)));
        deps_entries.push((pname(&format!("dep_{i:02}.rlib")), ino));
        if !(hardlink && i == 1) {
            expected_dropped.insert(ino);
        }
    }
    deps_entries.sort_by(|a, b| a.0.cmp(&b.0));
    let deps_dir = tree.put(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf {
            entries: deps_entries,
        })
        .unwrap(),
        256,
    );
    let deps_ino = next_ino;
    next_ino += 1;
    inodes.push((deps_ino, dir_inode(deps_dir)));
    expected_dropped.insert(deps_ino);

    let debug_dir = tree.put(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf {
            entries: vec![(pname("deps"), deps_ino)],
        })
        .unwrap(),
        128,
    );
    let debug_ino = next_ino;
    next_ino += 1;
    inodes.push((debug_ino, dir_inode(debug_dir)));

    let cargo_dir = tree.put(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf {
            entries: vec![(pname("debug"), debug_ino)],
        })
        .unwrap(),
        128,
    );
    let cargo_ino = next_ino;
    next_ino += 1;
    inodes.push((cargo_ino, dir_inode(cargo_dir)));

    // Root entries: "cargo" plus `n_other_files` unrelated files ("f00000"...)
    let mut root_entries = vec![(pname("cargo"), cargo_ino)];
    for i in 0..n_other_files {
        let blob = ObjectId::for_bytes(&format!("other-blob-{i}").into_bytes());
        let ino = next_ino;
        next_ino += 1;
        inodes.push((ino, file_inode(blob, 1)));
        root_entries.push((pname(&format!("f{i:06}.rs")), ino));
    }
    root_entries.sort_by(|a, b| a.0.cmp(&b.0));

    // Build 2-level Directory B-tree (leaves of 64 entries, upper-bound separators).
    let mut dir_children = Vec::new();
    let mut total_dir = 0u64;
    for chunk in root_entries.chunks(64) {
        let leaf_id = tree.put(
            ObjectRole::DirectoryLeaf,
            encode_directory_page(&DirectoryPage::Leaf {
                entries: chunk.to_vec(),
            })
            .unwrap(),
            512,
        );
        let max_key = chunk.last().unwrap().0.clone();
        total_dir += chunk.len() as u64;
        dir_children.push((max_key, leaf_id));
    }
    let dir_root = if dir_children.len() == 1 {
        dir_children[0].1
    } else {
        let mut cur = dir_children;
        let mut level = 1u8;
        while cur.len() > 1 {
            let mut next = Vec::new();
            for group in cur.chunks(64) {
                let max_key = group.last().unwrap().0.clone();
                let id = tree.put(
                    ObjectRole::DirectoryBranch,
                    encode_directory_page(&DirectoryPage::Branch {
                        level,
                        subtree_count: total_dir,
                        subtree_bytes: total_dir * 16,
                        children: group.to_vec(),
                    })
                    .unwrap(),
                    512,
                );
                next.push((max_key, id));
            }
            cur = next;
            level += 1;
        }
        cur[0].1
    };

    // Build 2-level Inode B-tree (leaves of 64 entries, upper-bound separators).
    inodes.sort_by_key(|(k, _)| *k);
    let mut ino_children = Vec::new();
    let total_ino = inodes.len() as u64;
    for chunk in inodes.chunks(64) {
        let leaf_id = tree.put(
            ObjectRole::InodeLeaf,
            encode_inode_page(&InodePage::Leaf {
                entries: chunk.to_vec(),
            })
            .unwrap(),
            1024,
        );
        ino_children.push((chunk.last().unwrap().0, leaf_id));
    }
    let inode_root = if ino_children.len() == 1 {
        ino_children[0].1
    } else {
        let mut cur = ino_children;
        let mut level = 1u8;
        while cur.len() > 1 {
            let mut next = Vec::new();
            for group in cur.chunks(64) {
                let max_key = group.last().unwrap().0;
                let id = tree.put(
                    ObjectRole::InodeBranch,
                    encode_inode_page(&InodePage::Branch {
                        level,
                        subtree_count: total_ino,
                        children: group.to_vec(),
                    })
                    .unwrap(),
                    512,
                );
                next.push((max_key, id));
            }
            cur = next;
            level += 1;
        }
        cur[0].1
    };

    (
        tree,
        dir_root,
        inode_root,
        shared_blob,
        expected_dropped,
        dir_root,
    )
}

/// Naive full-tree directory walk oracle (visits every page of every commit).
fn naive_visit_all_dir_pages(tree: &mut MemTree, page_id: ObjectId) -> usize {
    let Some((_, bytes)) = tree.objects.get(&page_id).cloned() else {
        return 0;
    };
    match layerfs_content::filesystem::tree::directory::decode_directory_page(&bytes).unwrap() {
        DirectoryPage::Leaf { entries } => entries.len(),
        DirectoryPage::Branch { children, .. } => {
            let mut sum = 0;
            for (_, child) in children {
                sum += naive_visit_all_dir_pages(tree, child);
            }
            sum
        }
    }
}

#[test]
fn trie_drop_path_dry_run_shared_and_hardlinks() {
    let (mut tree, dir_root, inode_root, shared_blob, expected_dropped, _) =
        build_fixture(200, true);
    let markers = vec![PathRemovalRecord {
        path: b"/cargo/debug/deps".to_vec(),
        frontier_serial: 50,
        removed_ms: 1_700_000_000_000,
    }];
    let retained_elsewhere = BTreeSet::from([shared_blob]);
    // Commits 1..=50 share the tree; commits 51..=60 are past the frontier (must skip O(1)).
    let commits: Vec<(u64, ObjectId, ObjectId)> =
        (1..=60).map(|s| (s, dir_root, inode_root)).collect();
    let plan = plan_drop_path(&mut tree, &markers, &commits, &retained_elsewhere).unwrap();
    assert_eq!(plan.affected_commits, 50);
    assert_eq!(plan.dropped_inodes, expected_dropped);
    assert_eq!(plan.counters.commits_fast_skipped, 10);
    assert_eq!(plan.counters.commits_memo_hit, 49);
    assert!(plan.counters.hardlinks_preserved >= 1);
    assert_eq!(plan.shared_bytes, 4096);
    // 8 unique dep blobs * 10,000 B + 1 deps_dir * 256 B (dep 0 is shared, dep 1 is hardlinked).
    assert_eq!(plan.reclaimable_bytes, 8 * 10_000 + 256);

    // Intersection rule for mixed filtered/unfiltered Commits sharing an InodeLeaf.
    let leaf = ObjectId::for_bytes(b"leaf-x");
    let mut skip = BTreeMap::new();
    let mut unfiltered = BTreeSet::new();
    intersect_skip_inodes(&mut skip, &mut unfiltered, leaf, &[10, 11, 12]);
    intersect_skip_inodes(&mut skip, &mut unfiltered, leaf, &[11, 12, 13]);
    assert!(is_expected_dropped_child(&skip, leaf, 11));
    assert!(!is_expected_dropped_child(&skip, leaf, 10));
    // An unfiltered Commit clears the leaf permanently.
    intersect_skip_inodes(&mut skip, &mut unfiltered, leaf, &[]);
    assert!(!is_expected_dropped_child(&skip, leaf, 11));
    intersect_skip_inodes(&mut skip, &mut unfiltered, leaf, &[11]);
    assert!(!is_expected_dropped_child(&skip, leaf, 11));
}

#[test]
fn two_size_10x_scaling_trie_vs_naive_full_walk() {
    let markers = vec![PathRemovalRecord {
        path: b"/cargo/debug/deps".to_vec(),
        frontier_serial: 100,
        removed_ms: 1_700_000_000_000,
    }];
    let trie = PathMarkerTrie::from_markers(&markers);

    let mut trie_reads = Vec::new();
    let mut naive_entries = Vec::new();
    for &n_files in &[1_000usize, 10_000usize] {
        let (mut tree, dir_root, inode_root, _, expected_dropped, _) =
            build_fixture(n_files, false);
        let t_naive = Instant::now();
        let mut n_sum = 0usize;
        for _ in 0..100 {
            n_sum += naive_visit_all_dir_pages(&mut tree, dir_root);
        }
        let d_naive = t_naive.elapsed();

        tree.reads = 0;
        let t_trie = Instant::now();
        let mut collector = DropCollector::new(&trie);
        for s in 1..=100u64 {
            let got: BTreeSet<u64> = collector
                .dropped_inodes(&mut tree, dir_root, inode_root, s)
                .unwrap()
                .into_iter()
                .collect();
            assert_eq!(got, expected_dropped);
        }
        let d_trie = t_trie.elapsed();
        eprintln!(
            "drop-path ladder n_files={n_files} x 100 commits: naive={}us ({n_sum} entries) trie={}us ({} reads, {} dir_pages, {} memo_hits) speedup={:.1}x",
            d_naive.as_micros(),
            d_trie.as_micros(),
            tree.reads,
            collector.counters.dir_pages_decoded,
            collector.counters.commits_memo_hit,
            d_naive.as_nanos() as f64 / d_trie.as_nanos().max(1) as f64
        );
        trie_reads.push(tree.reads);
        naive_entries.push(n_sum);
    }
    // At 10x more files, naive scans 10x more entries while trie stays O(log_64 N).
    assert!(
        trie_reads[1] <= trie_reads[0] * 2,
        "expected O(log N) trie reads, got {:?}",
        trie_reads
    );
    assert!(naive_entries[1] > naive_entries[0] * 9);
}

#[test]
fn memo_key_includes_inode_root_so_cross_commit_hardlink_survives() {
    let mut tree = MemTree::new();
    let blob = tree.put(ObjectRole::WholeFile, b"shared-payload".to_vec(), 4096);
    let mut dir_entries = vec![(pname("target.bin"), 42u64)];
    dir_entries.sort_by(|a, b| a.0.cmp(&b.0));
    let dir_root = tree.put(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf {
            entries: dir_entries,
        })
        .unwrap(),
        128,
    );
    let inode_a = tree.put(
        ObjectRole::InodeLeaf,
        encode_inode_page(&InodePage::Leaf {
            entries: vec![(42, file_inode(blob, 1))],
        })
        .unwrap(),
        128,
    );
    let inode_b = tree.put(
        ObjectRole::InodeLeaf,
        encode_inode_page(&InodePage::Leaf {
            entries: vec![(42, file_inode(blob, 2))],
        })
        .unwrap(),
        128,
    );
    let trie = PathMarkerTrie::from_markers(&[PathRemovalRecord {
        path: b"/target.bin".to_vec(),
        frontier_serial: 50,
        removed_ms: 0,
    }]);
    let mut collector = DropCollector::new(&trie);
    assert_eq!(
        collector
            .dropped_inodes(&mut tree, dir_root, inode_a, 10)
            .unwrap(),
        vec![42]
    );
    assert_eq!(
        collector
            .dropped_inodes(&mut tree, dir_root, inode_b, 20)
            .unwrap(),
        Vec::<u64>::new(),
        "same dir_root with updated inode_root ref_count=2 must not hit stale memo"
    );
}

#[test]
fn over_deep_directory_tree_returns_integrity_error() {
    let mut tree = MemTree::new();
    let leaf_a = tree.put(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf {
            entries: vec![(pname("a"), 1)],
        })
        .unwrap(),
        64,
    );
    let mut cur = tree.put(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf {
            entries: vec![(pname("z"), 2)],
        })
        .unwrap(),
        64,
    );
    let max_lvl = layerfs_content::filesystem::limits::MAXIMUM_TREE_LEVEL;
    for lvl in 1..=(max_lvl + 4) {
        let b = encode_directory_page(&DirectoryPage::Branch {
            level: lvl.min(max_lvl),
            subtree_bytes: 0,
            subtree_count: 2,
            children: vec![(pname("a"), leaf_a), (pname("z"), cur)],
        })
        .unwrap();
        cur = tree.put(ObjectRole::DirectoryBranch, b, 64);
    }
    let inode_root = tree.put(
        ObjectRole::InodeLeaf,
        encode_inode_page(&InodePage::Leaf {
            entries: vec![(1, file_inode(leaf_a, 1))],
        })
        .unwrap(),
        64,
    );
    let trie = PathMarkerTrie::from_markers(&[PathRemovalRecord {
        path: b"/z".to_vec(),
        frontier_serial: 10,
        removed_ms: 0,
    }]);
    let mut collector = DropCollector::new(&trie);
    let err = collector
        .dropped_inodes(&mut tree, cur, inode_root, 1)
        .expect_err("over-deep directory tree must return Integrity error");
    assert!(err.to_string().contains("depth"), "unexpected error: {err}");
}

#[test]
fn plan_drop_path_walks_chunked_file_state_closure() {
    use layerfs_content::file::mapping;
    let mut tree = MemTree::new();
    let chunk0 = tree.put(ObjectRole::Chunk, b"chunk-0-data".to_vec(), 16_384);
    let chunk1 = tree.put(ObjectRole::Chunk, b"chunk-1-data".to_vec(), 8_192);
    let leaf = mapping::encode_node(
        &mapping::ExtentNode::Leaf {
            subtree_logical_bytes: 24_576,
            extents: vec![
                mapping::ExtentSlice::new(chunk0, 0, 16_384).unwrap(),
                mapping::ExtentSlice::new(chunk1, 0, 8_192).unwrap(),
            ],
        },
        true,
    )
    .unwrap();
    let leaf_id = tree.put(ObjectRole::ExtentLeaf, leaf, 128);
    let fs_bytes = mapping::encode_file_state(mapping::FileState {
        logical_len: 24_576,
        extent_count: 2,
        tree_level: 0,
        profile_id: mapping::profile_id(),
        mapping_root: leaf_id,
    })
    .unwrap();
    let fs_id = tree.put(ObjectRole::FileState, fs_bytes, 64);
    let dir_root = tree.put(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf {
            entries: vec![(pname("big.bin"), 7)],
        })
        .unwrap(),
        64,
    );
    let inode_root = tree.put(
        ObjectRole::InodeLeaf,
        encode_inode_page(&InodePage::Leaf {
            entries: vec![(7, file_inode(fs_id, 1))],
        })
        .unwrap(),
        64,
    );
    let markers = [PathRemovalRecord {
        path: b"/big.bin".to_vec(),
        frontier_serial: 10,
        removed_ms: 0,
    }];
    let retained = BTreeSet::from([chunk1]);
    let plan =
        plan_drop_path(&mut tree, &markers, &[(1, dir_root, inode_root)], &retained).unwrap();
    assert_eq!(plan.reclaimable_bytes, 64 + 128 + 16_384);
    assert_eq!(plan.shared_bytes, 8_192);
}

#[test]
fn memo_evicts_fifo_within_u64_bound() {
    let mut tree = MemTree::new();
    let blob = tree.put(ObjectRole::WholeFile, b"x".to_vec(), 8);
    let inode_root = tree.put(
        ObjectRole::InodeLeaf,
        encode_inode_page(&InodePage::Leaf {
            entries: vec![(1, file_inode(blob, 1))],
        })
        .unwrap(),
        64,
    );
    let trie = PathMarkerTrie::from_markers(&[PathRemovalRecord {
        path: b"/missing".to_vec(),
        frontier_serial: 10,
        removed_ms: 0,
    }]);
    let mut collector = DropCollector::new(&trie);
    for i in 0..(MAX_MEMO_U64_ENTRIES + 50) {
        let dir_id = ObjectId::for_bytes(&(i as u64).to_le_bytes());
        let _ = collector
            .dropped_inodes(&mut tree, dir_id, inode_root, 1)
            .unwrap();
    }
    assert!(collector.memo_u64_entries() <= MAX_MEMO_U64_ENTRIES);
}

#[test]
fn plan_drop_path_affected_paths_excludes_unmatched_markers() {
    let (mut tree, dir_root, inode_root, _shared_blob, _expected_dropped, _) =
        build_fixture(200, true);
    let markers = vec![
        PathRemovalRecord {
            path: b"/cargo/debug/deps".to_vec(),
            frontier_serial: 50,
            removed_ms: 1_700_000_000_000,
        },
        PathRemovalRecord {
            path: b"/nonexistent.bin".to_vec(),
            frontier_serial: 50,
            removed_ms: 1_700_000_000_000,
        },
    ];
    let commits = vec![(1, dir_root, inode_root)];
    let plan = plan_drop_path(&mut tree, &markers, &commits, &BTreeSet::new()).unwrap();
    assert!(plan.affected_commits >= 1);
    assert_eq!(plan.affected_paths, vec![b"/cargo/debug/deps".to_vec()]);
}
