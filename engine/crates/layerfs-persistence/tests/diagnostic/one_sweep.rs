//! Targeted regressions for the one-sweep PostgreSQL/SQLite diagnostic design.
use crate::support;
use layerfs_content::{
    file::mapping::{self, ExtentNode, ExtentSlice},
    filesystem::{
        tree::directory::{encode_directory_page, DirectoryPage},
        PathName,
    },
    FinalizedObject, ObjectRole,
};
use layerfs_history::*;
use layerfs_persistence::diagnostic::Outcome;
use layerfs_storage::{
    encoding::{codec::CompressionWorkspace, encode_full},
    location::{ObjectLocation, PackDomain},
    pack::{assemble, build_group, layout::PackLane},
    port::{PackPersistence, Publication, PublishedPack, Reserve},
    save::SaveProfile,
    StorageCapacities,
};
use std::sync::Arc;
use support::doctor::{clean, failure, Fixture};

#[test]
fn cut1_unreachable_directory_leaf_with_high_serial_fails_objects() {
    let f = Fixture::new();
    let bad = FinalizedObject::new(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf {
            entries: vec![(PathName::new("overflow").unwrap(), (i64::MAX as u64) + 1)],
        })
        .unwrap(),
    )
    .unwrap();
    assert!(bad.references().is_empty());
    f.put(bad.role(), bad.canonical().to_vec());
    let out = f.audit(false);
    failure(&out, "store.objects");
}

#[test]
fn dense_pack_crossing_1024_objects_is_audited_once() {
    let f = Fixture::new();
    let caps = StorageCapacities::from_policy(f.policy).unwrap();
    let mut ws = CompressionWorkspace::new().unwrap();
    let mut prof = SaveProfile::default();
    let count = 1025usize;
    let mut records = Vec::with_capacity(count);
    let mut objs = Vec::with_capacity(count);
    for i in 0..count {
        let obj = FinalizedObject::new(
            ObjectRole::DirectoryLeaf,
            encode_directory_page(&DirectoryPage::Leaf {
                entries: vec![(PathName::new(&format!("dense-{i:04}")).unwrap(), 1)],
            })
            .unwrap(),
        )
        .unwrap();
        let enc = encode_full(obj.canonical(), obj.role(), &caps, &mut ws, &mut prof).unwrap();
        assert_eq!(enc.lane, PackLane::Ordinary);
        records.push(enc.record);
        objs.push(obj);
    }
    let groups: Vec<_> = records
        .chunks(128)
        .map(|chunk| build_group(PackLane::Ordinary, chunk, None).unwrap())
        .collect();
    let body = assemble(PackLane::Ordinary, &groups).unwrap();
    let reserved = f
        .handles
        .storage
        .reserve(Reserve {
            packs: 1,
            ordinals: 0,
        })
        .unwrap();
    let locs = objs
        .iter()
        .enumerate()
        .map(|(i, obj)| ObjectLocation {
            object_id: obj.id(),
            role: obj.role(),
            canonical_length: obj.canonical_len(),
            pack_id: reserved.first_pack_id,
            group_number: i / 128,
            record_number: i % 128,
            base: None,
        })
        .collect();
    f.handles
        .storage
        .publish(&Publication {
            packs: vec![PublishedPack::seal(
                reserved.first_pack_id,
                PackDomain::Metadata,
                Arc::new(body),
            )],
            objects: locs,
            ..Publication::default()
        })
        .unwrap();
    let out = f.audit(false);
    clean(&out);
    assert!(
        out.iter()
            .any(|o| o.id == "store.packs.summary" && o.message.starts_with("1 packs")),
        "{out:?}"
    );
    assert!(
        out.iter()
            .any(|o| o.id == "store.objects.summary" && o.message.starts_with("1025 winning")),
        "{out:?}"
    );
}

#[test]
fn zero_winner_corrupt_pack_and_bad_losing_record_fail_packs_only() {
    // 1) Zero-winner pack with an invalid record still fails store.packs.
    let f = Fixture::new();
    let body = assemble(
        PackLane::Ordinary,
        &[build_group(PackLane::Ordinary, &[vec![99u8, 1, 2, 3]], None).unwrap()],
    )
    .unwrap();
    let reserved = f
        .handles
        .storage
        .reserve(Reserve {
            packs: 1,
            ordinals: 0,
        })
        .unwrap();
    f.handles
        .storage
        .publish(&Publication {
            packs: vec![PublishedPack::seal(
                reserved.first_pack_id,
                PackDomain::Metadata,
                Arc::new(body),
            )],
            ..Publication::default()
        })
        .unwrap();
    let out = f.audit(false);
    failure(&out, "store.packs");
    assert!(
        !out.iter()
            .any(|o| o.id == "store.objects" && o.outcome == Outcome::Fail),
        "{out:?}"
    );

    // 2) Bad unlocated losing record alongside valid winner fails store.packs only.
    let f2 = Fixture::new();
    let good = FinalizedObject::new(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf {
            entries: vec![(PathName::new("ok").unwrap(), 1)],
        })
        .unwrap(),
    )
    .unwrap();
    let g_enc = encode_full(
        good.canonical(),
        good.role(),
        &StorageCapacities::from_policy(f2.policy).unwrap(),
        &mut CompressionWorkspace::new().unwrap(),
        &mut SaveProfile::default(),
    )
    .unwrap();
    let bad_rec = vec![99u8, 1, 2, 3];
    let body2 = assemble(
        PackLane::Ordinary,
        &[build_group(PackLane::Ordinary, &[g_enc.record, bad_rec], None).unwrap()],
    )
    .unwrap();
    f2.body(&good, PackLane::Ordinary, body2, vec![]);
    let out2 = f2.audit(false);
    failure(&out2, "store.packs");
    assert!(
        !out2
            .iter()
            .any(|o| o.id == "store.objects" && o.outcome == Outcome::Fail),
        "{out2:?}"
    );
}

#[test]
fn chunk_facts_reuse_catches_second_oob_extent_leaf() {
    let f = Fixture::new();
    let chunk = f
        .put(
            ObjectRole::Chunk,
            mapping::encode_chunk_object(b"abcd").unwrap(),
        )
        .id();
    let _ok_leaf = f.put(
        ObjectRole::ExtentLeaf,
        mapping::encode_node(
            &ExtentNode::Leaf {
                subtree_logical_bytes: 4,
                extents: vec![ExtentSlice::new(chunk, 0, 4).unwrap()],
            },
            true,
        )
        .unwrap(),
    );
    let bad_leaf = f.put(
        ObjectRole::ExtentLeaf,
        mapping::encode_node(
            &ExtentNode::Leaf {
                subtree_logical_bytes: 4,
                extents: vec![ExtentSlice::new(chunk, 2, 4).unwrap()],
            },
            true,
        )
        .unwrap(),
    );
    let out = f.audit(false);
    failure(&out, "store.objects");
    assert!(
        out.iter().any(|o| o.id == "store.objects"
            && o.outcome == Outcome::Fail
            && o.object == Some(bad_leaf.id())),
        "{out:?}"
    );
}

#[test]
fn history_indexed_peeling_handles_merges_cycles_and_two_sizes() {
    for len in [64usize, 256usize] {
        let f = Fixture::new();
        let h = &f.handles.history;
        let s = h
            .initialize_layerstack(&StackInitialization {
                logical: 0,
                stack: support::stack(1),
                name: support::name("s1"),
                scope: support::root(200),
                profile: support::root(201),
                genesis_root: support::root(0),
            })
            .unwrap();
        let b1 = support::branch_id(1);
        let b2 = support::branch_id(2);
        h.fork(&ForkRequest {
            stack: s.id,
            branch: b1,
            name: support::name("b1"),
            source: ForkSource::Layer(s.head_layer),
        })
        .unwrap();
        h.fork(&ForkRequest {
            stack: s.id,
            branch: b2,
            name: support::name("b2"),
            source: ForkSource::Layer(s.head_layer),
        })
        .unwrap();
        let mut tag = 0u32;
        let mut last_b2 = None;
        for i in 0..len {
            let br = if i % 2 == 0 { b1 } else { b2 };
            let snap = h.branch_snapshot(br).unwrap().unwrap();
            tag += 1;
            let second = if br == b1 {
                last_b2.take().map(NodeId::Commit)
            } else {
                None
            };
            let res = h
                .commit_branch(&CommitRequest {
                    branch: br,
                    expected_head: snap.branch.head_commit,
                    expected_base: snap.branch.base_layer,
                    expected_root: snap.effective_root,
                    candidate_root: layerfs_content::ObjectId::for_bytes(&tag.to_le_bytes()),
                    profile: snap.profile,
                    scope: snap.scope,
                    second_parent: second,
                    meta: CommitMeta::new(CommitVia::Files),
                    force: false,
                    required_head: None,
                })
                .unwrap();
            if let CommitOutcome::Committed { record, .. } = res {
                if br == b2 {
                    last_b2 = Some(record.id);
                }
            }
        }
        let out = f.audit(true);
        clean(&out);
    }
}

#[test]
fn scratch_mem_records_spill_past_512kib_during_namespace_qualification() {
    use layerfs_content::{
        encode_whole_file_payload,
        filesystem::{
            root::profile_id,
            scope_for_seed,
            tree::{
                attribute::PortableMetadata,
                inode::{encode_inode_page, InodePage},
            },
            FilesystemRoot,
        },
        inode_leaf::{encode_inode_value, InodeKind, InodeMetadata, InodeValue},
    };
    let f = Fixture::new();
    let content = f
        .put(
            ObjectRole::WholeFile,
            encode_whole_file_payload(b"spill").unwrap(),
        )
        .id();
    let file_val = InodeValue {
        kind: InodeKind::RegularFile,
        namespace_ref_count: 1,
        content_root: content,
        metadata_root: InodeMetadata::Inline(PortableMetadata {
            mode: 0o644,
            mtime_seconds: 0,
            mtime_nanoseconds: 0,
        }),
    };
    // 60 subdirectories x 100 files = 6,061 inodes (> 512 KiB in Scratch MemRecords).
    let mut inode_rows: Vec<(u64, InodeValue)> = Vec::with_capacity(6061);
    let mut root_entries = Vec::with_capacity(60);
    let mut next_serial = 2u64;
    for d in 0..60u64 {
        let dir_serial = next_serial;
        next_serial += 1;
        let mut entries = Vec::with_capacity(100);
        for k in 0..100u64 {
            let file_serial = next_serial;
            next_serial += 1;
            entries.push((PathName::new(&format!("f{k:03}")).unwrap(), file_serial));
            inode_rows.push((file_serial, file_val));
        }
        let dir_obj = f
            .put(
                ObjectRole::DirectoryLeaf,
                encode_directory_page(&DirectoryPage::Leaf { entries }).unwrap(),
            )
            .id();
        inode_rows.push((
            dir_serial,
            InodeValue {
                kind: InodeKind::Directory,
                namespace_ref_count: 1,
                content_root: dir_obj,
                metadata_root: InodeMetadata::Inline(PortableMetadata {
                    mode: 0o755,
                    mtime_seconds: 0,
                    mtime_nanoseconds: 0,
                }),
            },
        ));
        root_entries.push((PathName::new(&format!("d{d:02}")).unwrap(), dir_serial));
    }
    let root_dir = f
        .put(
            ObjectRole::DirectoryLeaf,
            encode_directory_page(&DirectoryPage::Leaf {
                entries: root_entries,
            })
            .unwrap(),
        )
        .id();
    inode_rows.push((
        1,
        InodeValue {
            kind: InodeKind::Directory,
            namespace_ref_count: 0,
            content_root: root_dir,
            metadata_root: InodeMetadata::Inline(PortableMetadata {
                mode: 0o755,
                mtime_seconds: 0,
                mtime_nanoseconds: 0,
            }),
        },
    ));
    inode_rows.sort_by_key(|(s, _)| *s);
    let mut children = Vec::new();
    for chunk in inode_rows.chunks(100) {
        let values = chunk.iter().map(|(_, v)| encode_inode_value(*v)).collect();
        let leaf_id = f.inode(
            encode_inode_page(&InodePage::Leaf {
                entries: chunk.to_vec(),
            })
            .unwrap(),
            values,
        );
        children.push((chunk.last().unwrap().0, leaf_id));
    }
    let table = f
        .put(
            ObjectRole::InodeBranch,
            encode_inode_page(&InodePage::Branch {
                level: 1,
                subtree_count: inode_rows.len() as u64,
                children,
            })
            .unwrap(),
        )
        .id();
    let root = f
        .put(
            ObjectRole::FilesystemRoot,
            FilesystemRoot::new(profile_id(), scope_for_seed([19; 32]), 1, table)
                .unwrap()
                .encode()
                .unwrap(),
        )
        .id();
    f.handles
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: support::stack(9),
            name: support::name("spill"),
            scope: scope_for_seed([19; 32]).object(),
            profile: profile_id(),
            genesis_root: root,
        })
        .unwrap();
    let out = f.audit(false);
    clean(&out);
}

#[test]
fn dangling_pack_id_fails_store_objects_instead_of_unknown() {
    let f = Fixture::new();
    let obj = f.put(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf {
            entries: vec![(PathName::new("dangling").unwrap(), 1)],
        })
        .unwrap(),
    );
    let raw = f.raw();
    let triggers: Vec<(String, String)> = raw
        .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name = 'pack'")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    raw.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    for (trigger, _) in &triggers {
        raw.execute_batch(&format!("DROP TRIGGER IF EXISTS \"{trigger}\";"))
            .unwrap();
    }
    let deleted = raw.execute("DELETE FROM pack", []).unwrap();
    assert_eq!(deleted, 1);
    for (_, sql) in &triggers {
        raw.execute_batch(sql).unwrap();
    }
    let out = f.audit(false);
    failure(&out, "store.objects");
    assert!(
        out.iter().any(|o| o.id == "store.objects"
            && o.outcome == Outcome::Fail
            && o.object == Some(obj.id())),
        "{out:?}"
    );
    assert!(
        !out.iter()
            .any(|o| o.id == "store.objects" && o.outcome == Outcome::Unknown),
        "{out:?}"
    );
}

#[test]
fn overlapping_ordinal_blocks_fail_store_objects_like_project_data() {
    use layerfs_content::{
        encode_whole_file_payload,
        filesystem::{
            root::profile_id,
            scope_for_seed,
            tree::{
                attribute::PortableMetadata,
                inode::{encode_inode_page, InodePage},
            },
            FilesystemRoot,
        },
        inode_leaf::{encode_inode_value, InodeKind, InodeMetadata, InodeValue},
    };
    let f = Fixture::new();
    let wf = f
        .put(
            ObjectRole::WholeFile,
            encode_whole_file_payload(b"ovl-file").unwrap(),
        )
        .id();
    let root_dir = f
        .put(
            ObjectRole::DirectoryLeaf,
            encode_directory_page(&DirectoryPage::Leaf {
                entries: vec![(PathName::new("f").unwrap(), 2)],
            })
            .unwrap(),
        )
        .id();
    let dir_val = InodeValue {
        kind: InodeKind::Directory,
        namespace_ref_count: 0,
        content_root: root_dir,
        metadata_root: InodeMetadata::Inline(PortableMetadata {
            mode: 0o755,
            mtime_seconds: 1,
            mtime_nanoseconds: 0,
        }),
    };
    let file_val = InodeValue {
        kind: InodeKind::RegularFile,
        namespace_ref_count: 1,
        content_root: wf,
        metadata_root: InodeMetadata::Inline(PortableMetadata {
            mode: 0o644,
            mtime_seconds: 1,
            mtime_nanoseconds: 0,
        }),
    };
    let leaf = f.inode(
        encode_inode_page(&InodePage::Leaf {
            entries: vec![(1, dir_val), (2, file_val)],
        })
        .unwrap(),
        vec![encode_inode_value(dir_val), encode_inode_value(file_val)],
    );
    let raw = f.raw();
    let first: u32 = raw
        .query_row(
            "SELECT MAX(first_ordinal) FROM inode_value_block",
            [],
            |r| r.get(0),
        )
        .unwrap();
    // Build a valid 2-entry block sharing file_val at ordinal first + 1.
    let tmp = Fixture::new();
    let enc_file = encode_inode_value(file_val);
    tmp.inode(
        encode_inode_page(&InodePage::Leaf {
            entries: vec![(2, file_val), (3, file_val)],
        })
        .unwrap(),
        vec![enc_file, enc_file],
    );
    let overlap_body: Vec<u8> = tmp
        .raw()
        .query_row(
            "SELECT body FROM inode_value_block WHERE first_ordinal=1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    raw.execute(
        "INSERT INTO inode_value_block(first_ordinal,last_ordinal,body) VALUES(?1,?2,?3)",
        rusqlite::params![first + 1, first + 2, overlap_body],
    )
    .unwrap();
    let scope = scope_for_seed([77; 32]);
    let root = f
        .put(
            ObjectRole::FilesystemRoot,
            FilesystemRoot::new(profile_id(), scope, 1, leaf)
                .unwrap()
                .encode()
                .unwrap(),
        )
        .id();
    let stack = support::stack(44);
    f.handles
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack,
            name: support::name("ovl"),
            scope: scope.object(),
            profile: profile_id(),
            genesis_root: root,
        })
        .unwrap();
    let out = f.audit(false);
    failure(&out, "store.catalog.ordinal_overlap");
    failure(&out, "store.objects");
    assert!(
        out.iter().any(|o| o.id == "store.objects"
            && o.object == Some(leaf)
            && o.outcome == Outcome::Fail),
        "{out:?}"
    );
    assert!(
        !out.iter().any(|o| o.id == "store.objects"
            && o.object == Some(leaf)
            && o.outcome == Outcome::Unknown),
        "{out:?}"
    );
    let mut proj = Vec::new();
    f.handles
        .diagnose_project(
            stack,
            layerfs_persistence::diagnostic::Options::default(),
            &mut |o| proj.push(o),
            &mut |_, _| {},
        )
        .unwrap();
    failure(&proj, "project.data");
}
