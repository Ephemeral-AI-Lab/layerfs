//! Regression tests for #1601: GC mark retains delta-base-only metadata objects
//! for delta decoding without walking their logical children, revisits an
//! object once if a logical reference reaches it later (across waves or within
//! one pack), and full Store audits accept compacted delta-base-only objects
//! while still failing live or orphan missing dependencies.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use crate::support;

use layerfs_content::{
    encode_whole_file_payload,
    file::mapping::{self, FileState},
    filesystem::{
        root::profile_id,
        scope_for_seed,
        tree::{
            attribute::PortableMetadata,
            directory::{encode_directory_page, DirectoryPage},
        },
        FilesystemRoot, PathName,
    },
    inode_leaf::{
        encode_inode_value, InodeKind, InodeLeaf, InodeLeafRow, InodeMetadata, InodeValue,
        LEAF_ROW_BYTES,
    },
    FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryCatalog, LayerStackId, LayerStackRecord,
    StackInitialization,
};
use layerfs_persistence::{
    diagnostic::{
        Observation as DiagnosticObservation, Options as DiagnosticOptions,
        Outcome as DiagnosticOutcome,
    },
    CompactPath, CompactRequest, PersistenceConfig, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::{
    encoding::{codec::CompressionWorkspace, encode_full, pool},
    location::{InodeValueRow, ObjectLocation, PackDomain},
    pack::{assemble, build_group, PackLane},
    port::{PackPersistence, Publication, PublishedPack, Reserve},
    save::SaveProfile,
    Storage, StorageCapacities,
};
use std::path::Path;
use std::sync::Arc;
use support::doctor::Fixture;
use support::{branch_id, name, root};

pub(super) fn initialize(handles: &SqliteHandles, tag: u8, genesis: ObjectId) -> LayerStackRecord {
    handles
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 10,
            stack: support::stack(tag),
            name: name(&format!("project-{tag}")),
            scope: root(200),
            profile: root(201),
            genesis_root: genesis,
        })
        .unwrap()
}

pub(super) fn fork(handles: &SqliteHandles, stack: LayerStackId, branch: BranchId, tag: u8) {
    let record = handles.history.layer_stack(stack).unwrap().unwrap();
    handles
        .history
        .fork(&ForkRequest {
            stack,
            branch,
            name: name(&format!("branch-{tag}")),
            source: ForkSource::Layer(record.head_layer),
        })
        .unwrap();
}

pub(super) fn whole_file(f: &Fixture, bytes: &[u8]) -> FinalizedObject {
    f.put(
        ObjectRole::WholeFile,
        encode_whole_file_payload(bytes).unwrap(),
    )
}

fn request(op: u8) -> CompactRequest {
    CompactRequest {
        op_id: [op; 16],
        ..CompactRequest::default()
    }
}

fn reopen(store: &Path) -> SqliteHandles {
    SqliteHandles::open_writable(
        PersistenceConfig::sqlite(store.to_path_buf())
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        b"doctor-adversarial",
        [71; 32],
    )
    .unwrap()
}

pub(super) fn file_inode_value(content: ObjectId) -> [u8; 73] {
    encode_inode_value(InodeValue {
        kind: InodeKind::RegularFile,
        namespace_ref_count: 1,
        content_root: content,
        metadata_root: InodeMetadata::Inline(PortableMetadata {
            mode: 0o644,
            mtime_seconds: 0,
            mtime_nanoseconds: 0,
        }),
    })
}

/// Encodes an `InodeLeaf` alongside its pooled ordinal body.
pub(super) fn pooled_inode_leaf_object(
    rows: Vec<InodeLeafRow>,
    ordinals: &[u32],
) -> (FinalizedObject, Vec<u8>) {
    let canonical = InodeLeaf {
        subtree_bytes: (LEAF_ROW_BYTES * rows.len()) as u64,
        rows,
    }
    .encode()
    .unwrap();
    let object = FinalizedObject::new(ObjectRole::InodeLeaf, canonical).unwrap();
    let body = layerfs_content::inode_leaf::pooled_body(object.canonical(), ordinals).unwrap();
    (object, body)
}

/// Stores `target` as a pooled delta over `base`, keeping `base` as its delta base.
fn store_pooled_leaf_delta(
    f: &Fixture,
    target: &FinalizedObject,
    target_body: &[u8],
    base: &FinalizedObject,
    base_body: &[u8],
    stored: Vec<InodeValueRow>,
) {
    let delta = pool::delta::build(base.id(), base_body, target_body, &mut usize::MAX.clone())
        .unwrap()
        .expect("target inode leaf must delta-encode against base");
    f.record(target, PackLane::Ordinary, delta, stored);
}

fn audit_problems(handles: &SqliteHandles) -> Vec<DiagnosticObservation> {
    let mut bad = Vec::new();
    handles
        .diagnose(DiagnosticOptions::default(), &mut |obs| {
            if matches!(
                obs.outcome,
                DiagnosticOutcome::Fail | DiagnosticOutcome::Unknown
            ) {
                bad.push(obs);
            }
        })
        .unwrap();
    bad
}

fn save_object(handles: &SqliteHandles, object: FinalizedObject) -> ObjectId {
    let id = object.id();
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    save.accept(object).unwrap();
    save.finish().unwrap();
    id
}

fn delete_object_location(store: &Path, id: ObjectId) {
    let raw = rusqlite::Connection::open(store).unwrap();
    raw.execute(
        "DELETE FROM content_signature WHERE object_id=?1",
        rusqlite::params![id.as_bytes().as_slice()],
    )
    .unwrap();
    raw.execute(
        "DELETE FROM object_location WHERE object_id=?1",
        rusqlite::params![id.as_bytes().as_slice()],
    )
    .unwrap();
}

#[test]
fn delta_base_only_metadata_object_does_not_mark_logical_children() {
    const SHARED: usize = 16;
    let f = Fixture::new();
    let shared_contents: Vec<ObjectId> = (0..SHARED)
        .map(|i| whole_file(&f, format!("shared-{i}").as_bytes()).id())
        .collect();
    let grandparent_dead = whole_file(&f, b"grandparent-only-dead-content").id();
    let parent_dead = whole_file(&f, b"parent-only-dead-content").id();
    let live_content = whole_file(&f, b"live-only-content").id();

    let first = f
        .handles
        .storage
        .reserve(Reserve {
            packs: 0,
            ordinals: SHARED + 3,
        })
        .unwrap()
        .first_ordinal;
    let shared_ords: Vec<u32> = (0..SHARED as u32).map(|i| first + i).collect();
    let gp_ord = first + SHARED as u32;
    let parent_ord = gp_ord + 1;
    let live_ord = gp_ord + 2;

    let shared_rows = || -> Vec<InodeLeafRow> {
        shared_contents
            .iter()
            .enumerate()
            .map(|(i, &c)| InodeLeafRow {
                serial: i as u64 + 1,
                value: file_inode_value(c),
            })
            .collect()
    };
    let tail_serial = SHARED as u64 + 1;

    let mut gp_rows = shared_rows();
    gp_rows.push(InodeLeafRow {
        serial: tail_serial,
        value: file_inode_value(grandparent_dead),
    });
    let mut gp_ords = shared_ords.clone();
    gp_ords.push(gp_ord);
    let (gp_leaf, gp_body) = pooled_inode_leaf_object(gp_rows, &gp_ords);
    let mut gp_stored: Vec<InodeValueRow> = shared_ords
        .iter()
        .zip(&shared_contents)
        .map(|(&ordinal, &c)| InodeValueRow {
            ordinal,
            value: file_inode_value(c),
        })
        .collect();
    gp_stored.push(InodeValueRow {
        ordinal: gp_ord,
        value: file_inode_value(grandparent_dead),
    });
    f.record(
        &gp_leaf,
        PackLane::Ordinary,
        pool::leaf::encode_full(&gp_body).unwrap(),
        gp_stored,
    );

    let mut base_rows = shared_rows();
    base_rows.push(InodeLeafRow {
        serial: tail_serial,
        value: file_inode_value(parent_dead),
    });
    let mut base_ords = shared_ords.clone();
    base_ords.push(parent_ord);
    let (base_leaf, base_body) = pooled_inode_leaf_object(base_rows, &base_ords);
    store_pooled_leaf_delta(
        &f,
        &base_leaf,
        &base_body,
        &gp_leaf,
        &gp_body,
        vec![InodeValueRow {
            ordinal: parent_ord,
            value: file_inode_value(parent_dead),
        }],
    );

    let mut live_rows = shared_rows();
    live_rows.push(InodeLeafRow {
        serial: tail_serial,
        value: file_inode_value(live_content),
    });
    let mut live_ords = shared_ords.clone();
    live_ords.push(live_ord);
    let (live_leaf, live_body) = pooled_inode_leaf_object(live_rows, &live_ords);
    store_pooled_leaf_delta(
        &f,
        &live_leaf,
        &live_body,
        &base_leaf,
        &base_body,
        vec![InodeValueRow {
            ordinal: live_ord,
            value: file_inode_value(live_content),
        }],
    );

    let stack = initialize(&f.handles, 1, live_leaf.id());
    fork(&f.handles, stack.id, branch_id(1), 1);

    let mark = f.handles.history.mark().unwrap();
    let objects = mark.objects();
    assert_eq!(objects.len(), SHARED + 4);
    assert!(objects.contains(live_leaf.id()));
    assert!(objects.contains(live_content));
    for &c in &shared_contents {
        assert!(objects.contains(c));
    }
    assert!(
        objects.contains(base_leaf.id()),
        "direct delta base must remain retained for decoding"
    );
    assert!(
        objects.contains(gp_leaf.id()),
        "transitive delta base must remain retained for decoding"
    );
    assert!(
        !objects.contains(parent_dead),
        "logical child of a delta-base-only metadata object must not be marked live"
    );
    assert!(
        !objects.contains(grandparent_dead),
        "logical child of a transitive delta-base-only metadata object must not be marked live"
    );
    let mut expected_bases = vec![base_leaf.id(), gp_leaf.id()];
    expected_bases.sort();
    assert_eq!(objects.waste().delta_base_references(), expected_bases);
    assert!(objects.waste().delta_bases_bytes() > 0);
}

/// Guards the promotion the change needs: it passes on the older mark too,
/// which walked the children of every object it reached.
#[test]
fn delta_base_promoted_to_logical_later_walks_its_logical_children_once() {
    const SHARED: usize = 16;
    let f = Fixture::new();
    let shared_contents: Vec<ObjectId> = (0..SHARED)
        .map(|i| whole_file(&f, format!("promo-shared-{i}").as_bytes()).id())
        .collect();
    let base_only_content = whole_file(&f, b"base-promoted-to-logical-content").id();
    let live_content = whole_file(&f, b"live-leaf-content").id();

    let first = f
        .handles
        .storage
        .reserve(Reserve {
            packs: 0,
            ordinals: SHARED + 2,
        })
        .unwrap()
        .first_ordinal;
    let shared_ords: Vec<u32> = (0..SHARED as u32).map(|i| first + i).collect();
    let base_ord = first + SHARED as u32;
    let live_ord = base_ord + 1;

    let shared_rows = || -> Vec<InodeLeafRow> {
        shared_contents
            .iter()
            .enumerate()
            .map(|(i, &c)| InodeLeafRow {
                serial: i as u64 + 1,
                value: file_inode_value(c),
            })
            .collect()
    };
    let tail_serial = SHARED as u64 + 1;

    let mut base_rows = shared_rows();
    base_rows.push(InodeLeafRow {
        serial: tail_serial,
        value: file_inode_value(base_only_content),
    });
    let mut base_ords = shared_ords.clone();
    base_ords.push(base_ord);
    let (base_leaf, base_body) = pooled_inode_leaf_object(base_rows, &base_ords);
    let mut base_stored: Vec<InodeValueRow> = shared_ords
        .iter()
        .zip(&shared_contents)
        .map(|(&ordinal, &c)| InodeValueRow {
            ordinal,
            value: file_inode_value(c),
        })
        .collect();
    base_stored.push(InodeValueRow {
        ordinal: base_ord,
        value: file_inode_value(base_only_content),
    });
    f.record(
        &base_leaf,
        PackLane::Ordinary,
        pool::leaf::encode_full(&base_body).unwrap(),
        base_stored,
    );

    let mut live_rows = shared_rows();
    live_rows.push(InodeLeafRow {
        serial: tail_serial,
        value: file_inode_value(live_content),
    });
    let mut live_ords = shared_ords.clone();
    live_ords.push(live_ord);
    let (live_leaf, live_body) = pooled_inode_leaf_object(live_rows, &live_ords);
    store_pooled_leaf_delta(
        &f,
        &live_leaf,
        &live_body,
        &base_leaf,
        &base_body,
        vec![InodeValueRow {
            ordinal: live_ord,
            value: file_inode_value(live_content),
        }],
    );

    // Put `base_leaf` two hops behind a root in separate packs so:
    // - wave 1 visits `live_leaf` (queues `base_leaf` as BASE) and
    //   `outer_wrapper` (queues `base_wrapper` as LOGICAL);
    // - wave 2 visits `base_leaf` as BASE (does not walk its logical children)
    //   and `base_wrapper` as LOGICAL (queues `base_leaf` as LOGICAL);
    // - wave 3 promotes `base_leaf` via `Marks::note` -> `Note::PromoteLogical`
    //   in `walk()` and walks its logical children once.
    let base_wrapper = f.put(
        ObjectRole::FileState,
        mapping::encode_file_state(FileState {
            logical_len: 1,
            extent_count: 1,
            tree_level: 0,
            profile_id: mapping::profile_id(),
            mapping_root: base_leaf.id(),
        })
        .unwrap(),
    );
    let outer_wrapper = f.put(
        ObjectRole::FileState,
        mapping::encode_file_state(FileState {
            logical_len: 1,
            extent_count: 1,
            tree_level: 0,
            profile_id: mapping::profile_id(),
            mapping_root: base_wrapper.id(),
        })
        .unwrap(),
    );

    let stack1 = initialize(&f.handles, 1, live_leaf.id());
    fork(&f.handles, stack1.id, branch_id(1), 1);
    let stack2 = initialize(&f.handles, 2, outer_wrapper.id());
    fork(&f.handles, stack2.id, branch_id(2), 2);

    let mark = f.handles.history.mark().unwrap();
    let objects = mark.objects();
    // Exact object count verifies the promoted base is recorded in `kept` once.
    assert_eq!(objects.len(), SHARED + 6);
    assert!(objects.contains(live_leaf.id()));
    assert!(objects.contains(outer_wrapper.id()));
    assert!(objects.contains(base_wrapper.id()));
    assert!(objects.contains(base_leaf.id()));
    assert!(objects.contains(live_content));
    for &c in &shared_contents {
        assert!(objects.contains(c));
    }
    assert!(
        objects.contains(base_only_content),
        "promoted delta base must walk its logical children"
    );
    assert!(
        objects.waste().delta_base_references().is_empty(),
        "promoted object is logically reachable, not delta-base-only waste"
    );
    assert_eq!(objects.waste().delta_bases_bytes(), 0);
}

/// As above, it also passes on the older mark: a guard of the promotion.
#[test]
fn delta_base_promoted_to_logical_inside_same_pack_walks_logical_children_once() {
    const SHARED: usize = 16;
    let f = Fixture::new();
    let shared_contents: Vec<ObjectId> = (0..SHARED)
        .map(|i| whole_file(&f, format!("same-pack-shared-{i}").as_bytes()).id())
        .collect();
    let base_only_content = whole_file(&f, b"same-pack-promoted-content").id();
    let live_content = whole_file(&f, b"same-pack-live-content").id();

    let first = f
        .handles
        .storage
        .reserve(Reserve {
            packs: 0,
            ordinals: SHARED + 2,
        })
        .unwrap()
        .first_ordinal;
    let shared_ords: Vec<u32> = (0..SHARED as u32).map(|i| first + i).collect();
    let base_ord = first + SHARED as u32;
    let live_ord = base_ord + 1;

    let shared_rows = || -> Vec<InodeLeafRow> {
        shared_contents
            .iter()
            .enumerate()
            .map(|(i, &c)| InodeLeafRow {
                serial: i as u64 + 1,
                value: file_inode_value(c),
            })
            .collect()
    };
    let tail_serial = SHARED as u64 + 1;

    let mut base_rows = shared_rows();
    base_rows.push(InodeLeafRow {
        serial: tail_serial,
        value: file_inode_value(base_only_content),
    });
    let mut base_ords = shared_ords.clone();
    base_ords.push(base_ord);
    let (base_leaf, base_body) = pooled_inode_leaf_object(base_rows, &base_ords);

    let mut live_rows = shared_rows();
    live_rows.push(InodeLeafRow {
        serial: tail_serial,
        value: file_inode_value(live_content),
    });
    let mut live_ords = shared_ords.clone();
    live_ords.push(live_ord);
    let (live_leaf, live_body) = pooled_inode_leaf_object(live_rows, &live_ords);

    let base_wrapper = FinalizedObject::new(
        ObjectRole::FileState,
        mapping::encode_file_state(FileState {
            logical_len: 1,
            extent_count: 1,
            tree_level: 0,
            profile_id: mapping::profile_id(),
            mapping_root: base_leaf.id(),
        })
        .unwrap(),
    )
    .unwrap();

    // Place base_leaf, live_leaf, and base_wrapper in ONE metadata pack so
    // `walk_rows` visits `live_leaf` first (marking `base_leaf` as BASE via
    // same-pack `reach()`), then visits `base_wrapper` (promoting `base_leaf`
    // via same-pack `reach()` `Note::PromoteLogical`).
    let capacities = StorageCapacities::from_policy(f.policy).unwrap();
    let wrapped_record = encode_full(
        base_wrapper.canonical(),
        ObjectRole::FileState,
        &capacities,
        &mut CompressionWorkspace::new().unwrap(),
        &mut SaveProfile::default(),
    )
    .unwrap()
    .record;
    let delta = pool::delta::build(
        base_leaf.id(),
        &base_body,
        &live_body,
        &mut usize::MAX.clone(),
    )
    .unwrap()
    .expect("live leaf must delta-encode against base leaf");
    let records = [
        pool::leaf::encode_full(&base_body).unwrap(),
        delta,
        wrapped_record,
    ];
    let body = assemble(
        PackLane::Ordinary,
        &[build_group(PackLane::Ordinary, &records, None).unwrap()],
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
    let mut values: Vec<InodeValueRow> = shared_ords
        .iter()
        .zip(&shared_contents)
        .map(|(&ordinal, &c)| InodeValueRow {
            ordinal,
            value: file_inode_value(c),
        })
        .collect();
    values.push(InodeValueRow {
        ordinal: base_ord,
        value: file_inode_value(base_only_content),
    });
    values.push(InodeValueRow {
        ordinal: live_ord,
        value: file_inode_value(live_content),
    });
    f.handles
        .storage
        .publish(&Publication {
            packs: vec![PublishedPack::seal(
                pack,
                PackDomain::for_lane(PackLane::Ordinary),
                Arc::new(body),
            )],
            objects: [&base_leaf, &live_leaf, &base_wrapper]
                .iter()
                .enumerate()
                .map(|(record_number, object)| ObjectLocation {
                    object_id: object.id(),
                    role: object.role(),
                    canonical_length: object.canonical_len(),
                    pack_id: pack,
                    group_number: 0,
                    record_number,
                    base: None,
                })
                .collect(),
            inode_values: values,
            ..Publication::default()
        })
        .unwrap();

    let stack1 = initialize(&f.handles, 1, live_leaf.id());
    fork(&f.handles, stack1.id, branch_id(1), 1);
    let stack2 = initialize(&f.handles, 2, base_wrapper.id());
    fork(&f.handles, stack2.id, branch_id(2), 2);

    let mark = f.handles.history.mark().unwrap();
    let objects = mark.objects();
    assert_eq!(objects.len(), SHARED + 5);
    assert!(objects.contains(live_leaf.id()));
    assert!(objects.contains(base_wrapper.id()));
    assert!(objects.contains(base_leaf.id()));
    assert!(objects.contains(live_content));
    for &c in &shared_contents {
        assert!(objects.contains(c));
    }
    assert!(
        objects.contains(base_only_content),
        "same-pack promoted delta base must walk its logical children"
    );
    assert!(
        objects.waste().delta_base_references().is_empty(),
        "same-pack promoted object is logically reachable, not delta-base-only waste"
    );
    assert_eq!(objects.waste().delta_bases_bytes(), 0);
}

#[test]
fn compact_reclaims_logical_children_of_delta_base_only_metadata_object_and_passes_full_audit() {
    const SHARED: usize = 16;
    let f = Fixture::new();
    let shared_contents: Vec<(ObjectId, Vec<u8>)> = (0..SHARED)
        .map(|i| {
            let bytes = format!("compact-shared-{i}").into_bytes();
            let id = whole_file(&f, &bytes).id();
            (id, bytes)
        })
        .collect();
    // Large incompressible dead file so dead bytes clear the rebuild threshold.
    let mut dead_payload = vec![0u8; 64 * 1024];
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for byte in &mut dead_payload {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *byte = x as u8;
    }
    let dead_content = whole_file(&f, &dead_payload).id();
    let live_bytes = b"compact-live-content";
    let live_content = whole_file(&f, live_bytes).id();

    let tail_serial = SHARED as u64 + 2;
    let mut dir_entries: Vec<(PathName, u64)> = (0..SHARED)
        .map(|i| (PathName::new(&format!("f{i:02}")).unwrap(), i as u64 + 2))
        .collect();
    dir_entries.push((PathName::new("tail").unwrap(), tail_serial));
    let root_dir = f
        .put(
            ObjectRole::DirectoryLeaf,
            encode_directory_page(&DirectoryPage::Leaf {
                entries: dir_entries,
            })
            .unwrap(),
        )
        .id();
    let dir_value = encode_inode_value(InodeValue {
        kind: InodeKind::Directory,
        namespace_ref_count: 0,
        content_root: root_dir,
        metadata_root: InodeMetadata::Inline(PortableMetadata {
            mode: 0o755,
            mtime_seconds: 0,
            mtime_nanoseconds: 0,
        }),
    });

    let first = f
        .handles
        .storage
        .reserve(Reserve {
            packs: 0,
            ordinals: SHARED + 3,
        })
        .unwrap()
        .first_ordinal;
    let dir_ord = first;
    let shared_ords: Vec<u32> = (0..SHARED as u32).map(|i| first + 1 + i).collect();
    let dead_ord = first + 1 + SHARED as u32;
    let live_ord = dead_ord + 1;

    let prefix_rows = || -> Vec<InodeLeafRow> {
        let mut rows = Vec::with_capacity(SHARED + 2);
        rows.push(InodeLeafRow {
            serial: 1,
            value: dir_value,
        });
        for (i, &(c, _)) in shared_contents.iter().enumerate() {
            rows.push(InodeLeafRow {
                serial: i as u64 + 2,
                value: file_inode_value(c),
            });
        }
        rows
    };

    let mut base_rows = prefix_rows();
    base_rows.push(InodeLeafRow {
        serial: tail_serial,
        value: file_inode_value(dead_content),
    });
    let mut base_ords = Vec::with_capacity(SHARED + 2);
    base_ords.push(dir_ord);
    base_ords.extend_from_slice(&shared_ords);
    base_ords.push(dead_ord);
    let (base_leaf, base_body) = pooled_inode_leaf_object(base_rows, &base_ords);
    let mut base_stored = Vec::with_capacity(SHARED + 2);
    base_stored.push(InodeValueRow {
        ordinal: dir_ord,
        value: dir_value,
    });
    for (&ordinal, &(c, _)) in shared_ords.iter().zip(&shared_contents) {
        base_stored.push(InodeValueRow {
            ordinal,
            value: file_inode_value(c),
        });
    }
    base_stored.push(InodeValueRow {
        ordinal: dead_ord,
        value: file_inode_value(dead_content),
    });
    f.record(
        &base_leaf,
        PackLane::Ordinary,
        pool::leaf::encode_full(&base_body).unwrap(),
        base_stored,
    );

    let mut live_rows = prefix_rows();
    live_rows.push(InodeLeafRow {
        serial: tail_serial,
        value: file_inode_value(live_content),
    });
    let mut live_ords = Vec::with_capacity(SHARED + 2);
    live_ords.push(dir_ord);
    live_ords.extend_from_slice(&shared_ords);
    live_ords.push(live_ord);
    let (live_leaf, live_body) = pooled_inode_leaf_object(live_rows, &live_ords);
    store_pooled_leaf_delta(
        &f,
        &live_leaf,
        &live_body,
        &base_leaf,
        &base_body,
        vec![InodeValueRow {
            ordinal: live_ord,
            value: file_inode_value(live_content),
        }],
    );

    let scope = scope_for_seed([11; 32]);
    let fs_root = f
        .put(
            ObjectRole::FilesystemRoot,
            FilesystemRoot::new(profile_id(), scope, 1, live_leaf.id())
                .unwrap()
                .encode()
                .unwrap(),
        )
        .id();
    let stack = f
        .handles
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 10,
            stack: support::stack(1),
            name: name("project-1"),
            scope: scope.object(),
            profile: profile_id(),
            genesis_root: fs_root,
        })
        .unwrap();
    fork(&f.handles, stack.id, branch_id(1), 1);

    let pre_audit = audit_problems(&f.handles);
    assert!(
        pre_audit.is_empty(),
        "full audit must pass before compaction: {pre_audit:?}"
    );

    let store = f.temp.join("store.sqlite");
    let receipt = f.handles.compact(&request(0x92)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert!(receipt.dead_bytes_bound >= dead_payload.len() as u64);
    assert_eq!(
        receipt.kept_waste.delta_base_references,
        vec![base_leaf.id().to_bytes()]
    );

    let reopened = reopen(&store);
    let post_audit = audit_problems(&reopened);
    assert!(
        post_audit.is_empty(),
        "full audit must pass after compaction drops delta-base-only logical children: {post_audit:?}"
    );

    let after = reopened.history.mark().unwrap();
    assert_eq!(after.objects().len(), SHARED + 5);
    assert!(after.objects().contains(fs_root));
    assert!(after.objects().contains(root_dir));
    assert!(after.objects().contains(live_leaf.id()));
    assert!(after.objects().contains(base_leaf.id()));
    assert!(after.objects().contains(live_content));
    assert!(!after.objects().contains(dead_content));
    let storage = Storage::new(reopened.storage.clone()).unwrap();
    let reader = storage.reader().unwrap();
    for &(id, ref expected) in &shared_contents {
        assert!(
            after.objects().contains(id),
            "shared live file {id} survived"
        );
        let raw = reader.read_objects(&[id]).unwrap().pop().unwrap();
        assert_eq!(raw, encode_whole_file_payload(expected).unwrap());
    }
    let raw_live = reader.read_objects(&[live_content]).unwrap().pop().unwrap();
    assert_eq!(raw_live, encode_whole_file_payload(live_bytes).unwrap());
    let rebuilt_leaf = reader
        .read_objects(&[live_leaf.id()])
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(rebuilt_leaf.as_slice(), live_leaf.canonical());
}

/// Builds and compacts a Store that retains a delta-base-only `InodeLeaf`
/// whose overwritten child was reclaimed, returning `(temp_dir, store_path, base_leaf_id)`.
fn compacted_store_with_base_only_leaf() -> (support::Temp, std::path::PathBuf, ObjectId) {
    const SHARED: usize = 16;
    let f = Fixture::new();
    let shared_contents: Vec<ObjectId> = (0..SHARED)
        .map(|i| whole_file(&f, format!("audit-shared-{i}").as_bytes()).id())
        .collect();
    let mut dead_payload = vec![0u8; 64 * 1024];
    let mut x = 0x517c_c1b7_2722_0a95u64;
    for byte in &mut dead_payload {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *byte = x as u8;
    }
    let dead_content = whole_file(&f, &dead_payload).id();
    let live_content = whole_file(&f, b"audit-live-content").id();

    let tail_serial = SHARED as u64 + 2;
    let mut dir_entries: Vec<(PathName, u64)> = (0..SHARED)
        .map(|i| (PathName::new(&format!("f{i:02}")).unwrap(), i as u64 + 2))
        .collect();
    dir_entries.push((PathName::new("tail").unwrap(), tail_serial));
    let root_dir = f
        .put(
            ObjectRole::DirectoryLeaf,
            encode_directory_page(&DirectoryPage::Leaf {
                entries: dir_entries,
            })
            .unwrap(),
        )
        .id();
    let dir_value = encode_inode_value(InodeValue {
        kind: InodeKind::Directory,
        namespace_ref_count: 0,
        content_root: root_dir,
        metadata_root: InodeMetadata::Inline(PortableMetadata {
            mode: 0o755,
            mtime_seconds: 0,
            mtime_nanoseconds: 0,
        }),
    });

    let first = f
        .handles
        .storage
        .reserve(Reserve {
            packs: 0,
            ordinals: SHARED + 3,
        })
        .unwrap()
        .first_ordinal;
    let dir_ord = first;
    let shared_ords: Vec<u32> = (0..SHARED as u32).map(|i| first + 1 + i).collect();
    let dead_ord = first + 1 + SHARED as u32;
    let live_ord = dead_ord + 1;

    let prefix_rows = || -> Vec<InodeLeafRow> {
        let mut rows = Vec::with_capacity(SHARED + 2);
        rows.push(InodeLeafRow {
            serial: 1,
            value: dir_value,
        });
        for (i, &c) in shared_contents.iter().enumerate() {
            rows.push(InodeLeafRow {
                serial: i as u64 + 2,
                value: file_inode_value(c),
            });
        }
        rows
    };

    let mut base_rows = prefix_rows();
    base_rows.push(InodeLeafRow {
        serial: tail_serial,
        value: file_inode_value(dead_content),
    });
    let mut base_ords = Vec::with_capacity(SHARED + 2);
    base_ords.push(dir_ord);
    base_ords.extend_from_slice(&shared_ords);
    base_ords.push(dead_ord);
    let (base_leaf, base_body) = pooled_inode_leaf_object(base_rows, &base_ords);
    let mut base_stored = Vec::with_capacity(SHARED + 2);
    base_stored.push(InodeValueRow {
        ordinal: dir_ord,
        value: dir_value,
    });
    for (&ordinal, &c) in shared_ords.iter().zip(&shared_contents) {
        base_stored.push(InodeValueRow {
            ordinal,
            value: file_inode_value(c),
        });
    }
    base_stored.push(InodeValueRow {
        ordinal: dead_ord,
        value: file_inode_value(dead_content),
    });
    f.record(
        &base_leaf,
        PackLane::Ordinary,
        pool::leaf::encode_full(&base_body).unwrap(),
        base_stored,
    );

    let mut live_rows = prefix_rows();
    live_rows.push(InodeLeafRow {
        serial: tail_serial,
        value: file_inode_value(live_content),
    });
    let mut live_ords = Vec::with_capacity(SHARED + 2);
    live_ords.push(dir_ord);
    live_ords.extend_from_slice(&shared_ords);
    live_ords.push(live_ord);
    let (live_leaf, live_body) = pooled_inode_leaf_object(live_rows, &live_ords);
    store_pooled_leaf_delta(
        &f,
        &live_leaf,
        &live_body,
        &base_leaf,
        &base_body,
        vec![InodeValueRow {
            ordinal: live_ord,
            value: file_inode_value(live_content),
        }],
    );

    let scope = scope_for_seed([12; 32]);
    let fs_root = f
        .put(
            ObjectRole::FilesystemRoot,
            FilesystemRoot::new(profile_id(), scope, 1, live_leaf.id())
                .unwrap()
                .encode()
                .unwrap(),
        )
        .id();
    let stack = f
        .handles
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 10,
            stack: support::stack(1),
            name: name("project-1"),
            scope: scope.object(),
            profile: profile_id(),
            genesis_root: fs_root,
        })
        .unwrap();
    fork(&f.handles, stack.id, branch_id(1), 1);

    let store = f.temp.join("store.sqlite");
    let receipt = f.handles.compact(&request(0x93)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    (f.temp, store, base_leaf.id())
}

#[test]
fn full_audit_still_fails_for_missing_child_of_orphan_and_live_objects() {
    // 1. In a Store holding an excused delta-base-only leaf, an unreferenced
    // orphan missing its child still fails `store.objects` specifically for
    // the orphan, while the base-only leaf is excused.
    {
        let (_f, store, base_leaf) = compacted_store_with_base_only_leaf();
        let handles = reopen(&store);
        let orphan_missing = save_object(
            &handles,
            FinalizedObject::new(
                ObjectRole::WholeFile,
                encode_whole_file_payload(b"orphan-child-to-delete").unwrap(),
            )
            .unwrap(),
        );
        let orphan_state = save_object(
            &handles,
            FinalizedObject::new(
                ObjectRole::FileState,
                mapping::encode_file_state(FileState {
                    logical_len: 1,
                    extent_count: 1,
                    tree_level: 0,
                    profile_id: mapping::profile_id(),
                    mapping_root: orphan_missing,
                })
                .unwrap(),
            )
            .unwrap()
            .with_references(vec![orphan_missing]),
        );

        delete_object_location(&store, orphan_missing);

        let problems = audit_problems(&handles);
        let obj_problems: Vec<_> = problems
            .iter()
            .filter(|o| o.id == "store.objects")
            .collect();
        assert_eq!(
            obj_problems.len(),
            1,
            "expected exactly one store.objects failure (for the orphan, not the excused base): {obj_problems:?}"
        );
        assert_eq!(obj_problems[0].outcome, DiagnosticOutcome::Fail);
        assert_eq!(obj_problems[0].object, Some(orphan_state));
        assert_ne!(obj_problems[0].object, Some(base_leaf));
    }

    // 2. A logically reachable object missing its child fails `store.objects`
    // specifically for that live object (and nothing else).
    {
        let f = Fixture::new();
        let live_missing = whole_file(&f, b"live-child-to-delete").id();
        let live_state = f.put(
            ObjectRole::FileState,
            mapping::encode_file_state(FileState {
                logical_len: 1,
                extent_count: 1,
                tree_level: 0,
                profile_id: mapping::profile_id(),
                mapping_root: live_missing,
            })
            .unwrap(),
        );
        let stack = initialize(&f.handles, 1, live_state.id());
        fork(&f.handles, stack.id, branch_id(1), 1);

        delete_object_location(&f.temp.join("store.sqlite"), live_missing);

        let problems = audit_problems(&f.handles);
        let obj_problems: Vec<_> = problems
            .iter()
            .filter(|o| o.id == "store.objects")
            .collect();
        assert_eq!(
            obj_problems.len(),
            1,
            "expected exactly one store.objects failure naming the live object: {obj_problems:?}"
        );
        assert_eq!(obj_problems[0].outcome, DiagnosticOutcome::Fail);
        assert_eq!(obj_problems[0].object, Some(live_state.id()));
    }
}

/// A branch over one file whose payload object has lost its locator. Returns
/// the file's state, the object with the missing child.
fn live_file_without_its_payload(store: &Path, handles: &SqliteHandles) -> ObjectId {
    let live_missing = save_object(
        handles,
        FinalizedObject::new(
            ObjectRole::WholeFile,
            encode_whole_file_payload(b"live-missing").unwrap(),
        )
        .unwrap(),
    );
    let live_state = save_object(
        handles,
        FinalizedObject::new(
            ObjectRole::FileState,
            mapping::encode_file_state(FileState {
                logical_len: 1,
                extent_count: 1,
                tree_level: 0,
                profile_id: mapping::profile_id(),
                mapping_root: live_missing,
            })
            .unwrap(),
        )
        .unwrap()
        .with_references(vec![live_missing]),
    );
    let stack3 = initialize(handles, 3, live_state);
    fork(handles, stack3.id, branch_id(3), 3);

    delete_object_location(store, live_missing);
    live_state
}

#[test]
fn full_audit_reports_unknown_for_unproven_base_only_and_fail_for_live_when_walk_is_incomplete() {
    let (_f, store, base_leaf) = compacted_store_with_base_only_leaf();
    let handles = reopen(&store);

    // Add a second stack pointing to a missing root object so the retained
    // closure walk cannot complete (`complete == false`).
    let missing_root = root(99);
    let stack2 = initialize(&handles, 2, missing_root);
    fork(&handles, stack2.id, branch_id(2), 2);

    let problems = audit_problems(&handles);
    let obj_problems: Vec<_> = problems
        .iter()
        .filter(|o| o.id == "store.objects")
        .collect();
    assert_eq!(
        obj_problems.len(),
        1,
        "incomplete closure walk should report unproven base-only leaf once: {obj_problems:?}"
    );
    assert_eq!(obj_problems[0].outcome, DiagnosticOutcome::Unknown);
    assert_eq!(obj_problems[0].object, Some(base_leaf));
    assert!(
        problems
            .iter()
            .any(|o| o.id == "store.objects.summary" && o.outcome == DiagnosticOutcome::Unknown),
        "store.objects.summary should be Unknown when incomplete with 0 failures: {problems:?}"
    );

    // Adding a logically reachable object with a missing child must still
    // report `Fail` for that object even while the walk is incomplete.
    let live_state = live_file_without_its_payload(&store, &handles);

    let problems2 = audit_problems(&handles);
    let obj_problems2: Vec<_> = problems2
        .iter()
        .filter(|o| o.id == "store.objects")
        .collect();
    assert_eq!(
        obj_problems2.len(),
        2,
        "expected Fail for live_state and Unknown for unproven base_leaf: {obj_problems2:?}"
    );
    assert!(
        obj_problems2
            .iter()
            .any(|o| o.object == Some(live_state) && o.outcome == DiagnosticOutcome::Fail),
        "logically reachable damaged object must still Fail: {obj_problems2:?}"
    );
    assert!(
        obj_problems2
            .iter()
            .any(|o| o.object == Some(base_leaf) && o.outcome == DiagnosticOutcome::Unknown),
        "unproven base-only object must remain Unknown: {obj_problems2:?}"
    );
    assert!(
        problems2
            .iter()
            .any(|o| o.id == "store.objects.summary" && o.outcome == DiagnosticOutcome::Fail),
        "store.objects.summary should be Fail when a live object failed: {problems2:?}"
    );
}

#[test]
fn a_payload_object_without_a_locator_leaves_the_full_audit_walk_incomplete() {
    let (_f, store, base_leaf) = compacted_store_with_base_only_leaf();
    let handles = reopen(&store);
    // The only gap in the retained closure is a payload object. The walk never
    // reads one that has its locator; one without it must still count as a gap.
    let live_state = live_file_without_its_payload(&store, &handles);

    let mut found: Vec<_> = audit_problems(&handles)
        .into_iter()
        .filter(|o| o.id == "store.objects")
        .map(|o| (o.object, o.outcome))
        .collect();
    found.sort_by_key(|&(object, _)| object != Some(live_state));
    assert_eq!(
        found,
        [
            (Some(live_state), DiagnosticOutcome::Fail),
            (Some(base_leaf), DiagnosticOutcome::Unknown),
        ]
    );
}
