//! On PostgreSQL, compaction reclaims what only a delta-base-only object still
//! names, and a full audit accepts the compacted Store (#1601).
use crate::support;

use layerfs_content::{
    encode_whole_file_payload,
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
use layerfs_history::{ForkRequest, ForkSource, HistoryCatalog, StackInitialization};
use layerfs_persistence::{
    diagnostic::{
        Observation as DiagnosticObservation, Options as DiagnosticOptions,
        Outcome as DiagnosticOutcome,
    },
    CompactPath, CompactRequest, PostgresHandles,
};
use layerfs_storage::{
    encoding::{codec::CompressionWorkspace, encode_full, pool},
    location::{InodeValueRow, ObjectLocation, PackDomain},
    pack::{assemble, build_group, PackLane},
    port::{PackPersistence, Publication, PublishedPack, Reserve},
    save::SaveProfile,
    Storage, StorageCapacities, StoragePolicy,
};
use std::sync::Arc;
use support::pg::{url, Schema};
use support::{branch_id, name, root};

const BINDING: &[u8] = b"postgresql-delta-base";
const CURSOR: [u8; 32] = [88; 32];

fn file_inode_value(content: ObjectId) -> [u8; 73] {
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

fn pooled_inode_leaf_object(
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

fn pg_put(handles: &PostgresHandles, role: ObjectRole, canonical: Vec<u8>) -> FinalizedObject {
    let obj = FinalizedObject::new(role, canonical).unwrap();
    let lane = PackLane::for_role(role);
    let capacities = StorageCapacities::from_policy(StoragePolicy::frozen_default()).unwrap();
    let rec = encode_full(
        obj.canonical(),
        role,
        &capacities,
        &mut CompressionWorkspace::new().unwrap(),
        &mut SaveProfile::default(),
    )
    .unwrap()
    .record;
    pg_record(handles, &obj, lane, rec, vec![]);
    obj
}

fn pg_record(
    handles: &PostgresHandles,
    object: &FinalizedObject,
    lane: PackLane,
    record: Vec<u8>,
    inode_values: Vec<InodeValueRow>,
) {
    let body = assemble(lane, &[build_group(lane, &[record], None).unwrap()]).unwrap();
    let pack = handles
        .storage
        .reserve(Reserve {
            packs: 1,
            ordinals: 0,
        })
        .unwrap()
        .first_pack_id;
    handles
        .storage
        .publish(&Publication {
            packs: vec![PublishedPack::seal(
                pack,
                PackDomain::for_lane(lane),
                Arc::new(body),
            )],
            objects: vec![ObjectLocation {
                object_id: object.id(),
                role: object.role(),
                canonical_length: object.canonical_len(),
                pack_id: pack,
                group_number: 0,
                record_number: 0,
                base: None,
            }],
            inode_values,
            ..Publication::default()
        })
        .unwrap();
}

fn incompressible(seed: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut x = seed | 1;
    for b in &mut out {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    out
}

fn fixture_resolver(
    host: &str,
    port: u16,
    _: std::time::Instant,
) -> std::io::Result<Vec<std::net::SocketAddr>> {
    std::net::ToSocketAddrs::to_socket_addrs(&(host, port)).map(|addrs| addrs.collect())
}

fn pg_audit_problems(schema: &Schema) -> Vec<DiagnosticObservation> {
    let diag = PostgresHandles::open_diagnostic(
        &schema.selection(),
        BINDING,
        CURSOR,
        None,
        &mut fixture_resolver,
    )
    .unwrap();
    let mut bad = Vec::new();
    diag.diagnose(DiagnosticOptions::default(), &mut |obs| {
        if matches!(
            obs.outcome,
            DiagnosticOutcome::Fail | DiagnosticOutcome::Unknown
        ) && obs.id != "store.database.relations.amcheck"
        {
            bad.push(obs);
        }
    })
    .unwrap();
    bad
}

#[test]
fn compaction_reclaims_the_children_of_a_delta_base_only_object_on_postgresql() {
    let Some(url) = url() else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL unset");
        return;
    };
    const SHARED: usize = 16;
    let schema = Schema::new(url, "delta_base");
    let handles = schema.create(BINDING, CURSOR);

    let shared_contents: Vec<(ObjectId, Vec<u8>)> = (0..SHARED)
        .map(|i| {
            let bytes = format!("pg-shared-{i}").into_bytes();
            let id = pg_put(
                &handles,
                ObjectRole::WholeFile,
                encode_whole_file_payload(&bytes).unwrap(),
            )
            .id();
            (id, bytes)
        })
        .collect();
    let dead_payload = incompressible(0x7777, 64 * 1024);
    let dead_content = pg_put(
        &handles,
        ObjectRole::WholeFile,
        encode_whole_file_payload(&dead_payload).unwrap(),
    )
    .id();
    let live_bytes = b"pg-live-content";
    let live_content = pg_put(
        &handles,
        ObjectRole::WholeFile,
        encode_whole_file_payload(live_bytes).unwrap(),
    )
    .id();

    let tail_serial = SHARED as u64 + 2;
    let mut dir_entries: Vec<(PathName, u64)> = (0..SHARED)
        .map(|i| (PathName::new(&format!("f{i:02}")).unwrap(), i as u64 + 2))
        .collect();
    dir_entries.push((PathName::new("tail").unwrap(), tail_serial));
    let root_dir = pg_put(
        &handles,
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

    let first = handles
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
        let mut rows = vec![InodeLeafRow {
            serial: 1,
            value: dir_value,
        }];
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
    let mut base_ords = vec![dir_ord];
    base_ords.extend_from_slice(&shared_ords);
    base_ords.push(dead_ord);
    let (base_leaf, base_body) = pooled_inode_leaf_object(base_rows, &base_ords);
    let mut base_stored = vec![InodeValueRow {
        ordinal: dir_ord,
        value: dir_value,
    }];
    for (&ord, &(c, _)) in shared_ords.iter().zip(&shared_contents) {
        base_stored.push(InodeValueRow {
            ordinal: ord,
            value: file_inode_value(c),
        });
    }
    base_stored.push(InodeValueRow {
        ordinal: dead_ord,
        value: file_inode_value(dead_content),
    });
    pg_record(
        &handles,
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
    let mut live_ords = vec![dir_ord];
    live_ords.extend_from_slice(&shared_ords);
    live_ords.push(live_ord);
    let (live_leaf, live_body) = pooled_inode_leaf_object(live_rows, &live_ords);
    let delta = pool::delta::build(
        base_leaf.id(),
        &base_body,
        &live_body,
        &mut usize::MAX.clone(),
    )
    .unwrap()
    .expect("pg leaf delta");
    pg_record(
        &handles,
        &live_leaf,
        PackLane::Ordinary,
        delta,
        vec![InodeValueRow {
            ordinal: live_ord,
            value: file_inode_value(live_content),
        }],
    );

    let scope = scope_for_seed([44; 32]);
    let fs_root = pg_put(
        &handles,
        ObjectRole::FilesystemRoot,
        FilesystemRoot::new(profile_id(), scope, 1, live_leaf.id())
            .unwrap()
            .encode()
            .unwrap(),
    )
    .id();
    let stack = handles
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 10,
            stack: support::stack(1),
            name: name("pg-project-1"),
            scope: scope.object(),
            profile: profile_id(),
            genesis_root: fs_root,
        })
        .unwrap();
    let record = handles.history.layer_stack(stack.id).unwrap().unwrap();
    handles
        .history
        .fork(&ForkRequest {
            stack: stack.id,
            branch: branch_id(1),
            name: name("pg-branch-1"),
            source: ForkSource::Layer(record.head_layer),
        })
        .unwrap();

    // The mark keeps the base leaf and not the content only it names.
    let mark = handles.history.mark().unwrap();
    assert!(mark.objects().contains(base_leaf.id()));
    assert!(!mark.objects().contains(dead_content));
    assert_eq!(
        mark.objects().waste().delta_base_references(),
        vec![base_leaf.id()]
    );

    let pre_audit = pg_audit_problems(&schema);
    assert!(pre_audit.is_empty(), "before compaction: {pre_audit:?}");

    let receipt = handles
        .compact(&CompactRequest {
            op_id: [0xE1; 16],
            ..CompactRequest::default()
        })
        .unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert!(receipt.dead_bytes_bound >= dead_payload.len() as u64);

    let post_audit = pg_audit_problems(&schema);
    assert!(post_audit.is_empty(), "after compaction: {post_audit:?}");

    // The live objects read back from the compacted Store.
    let reopened = schema.open(BINDING, CURSOR).unwrap();
    let after = reopened.history.mark().unwrap();
    assert!(!after.objects().contains(dead_content));
    assert!(after.objects().contains(base_leaf.id()));
    let storage = Storage::new(reopened.storage.clone()).unwrap();
    let reader = storage.reader().unwrap();
    assert_eq!(
        reader
            .read_objects(&[live_leaf.id()])
            .unwrap()
            .pop()
            .unwrap(),
        live_leaf.canonical()
    );
    assert_eq!(
        reader.read_objects(&[live_content]).unwrap().pop().unwrap(),
        encode_whole_file_payload(live_bytes).unwrap()
    );

    // A missing root leaves the audit's walk incomplete: the leaf is unproven.
    let missing_root = root(99);
    let s2 = reopened
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 10,
            stack: support::stack(2),
            name: name("pg-project-2"),
            scope: root(200),
            profile: root(201),
            genesis_root: missing_root,
        })
        .unwrap();
    let r2 = reopened.history.layer_stack(s2.id).unwrap().unwrap();
    reopened
        .history
        .fork(&ForkRequest {
            stack: s2.id,
            branch: branch_id(2),
            name: name("pg-branch-2"),
            source: ForkSource::Layer(r2.head_layer),
        })
        .unwrap();

    let incomplete_probs = pg_audit_problems(&schema);
    let obj_probs: Vec<_> = incomplete_probs
        .iter()
        .filter(|o| o.id == "store.objects")
        .collect();
    assert_eq!(obj_probs.len(), 1, "the base leaf, once: {obj_probs:?}");
    assert_eq!(obj_probs[0].outcome, DiagnosticOutcome::Unknown);
    assert_eq!(obj_probs[0].object, Some(base_leaf.id()));
}
