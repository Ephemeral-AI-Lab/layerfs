//! The merge record provider limits a whole write batch to 64 KiB.
use crate::support::Temp;
use layerfs_content::{
    build_filesystem, construct_bytes,
    filesystem::{
        scope_for_seed,
        tree::{attribute::PortableMetadata, entries::TreeTable},
        FilesystemRootId,
    },
    inode_leaf::{InodeKind, InodeMetadata, InodeValue},
    merge::{merge_roots, MergeInput, RulesFrom, WalkSide},
    AuthenticatedObjects, ConstructionPolicy, ContentError, ContentResult, DirectoryUpdate,
    FilesystemInput, FilesystemObjects, FilesystemResources, FinalizedConsumer, FinalizedObject,
    InodeUpdate, ObjectId, PathName,
};
use layerfs_persistence::{MergeScratch, RESIDENT_BYTES};
use layerfs_telemetry::timer::Timing;
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

#[derive(Clone, Default)]
struct Pool(Rc<RefCell<BTreeMap<ObjectId, Vec<u8>>>>);

impl FinalizedConsumer for Pool {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        let parts = object.into_parts();
        self.0.borrow_mut().insert(parts.id, parts.canonical);
        Ok(())
    }
}

impl AuthenticatedObjects for Pool {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let store = self.0.borrow();
        ids.iter()
            .map(|id| store.get(id).cloned().ok_or(ContentError::MissingObject))
            .collect()
    }
}

const POLICY: ConstructionPolicy = ConstructionPolicy::frozen_default();

const FRESH: u64 = 1_000_000;
const DISTINCT: u64 = 811;
const REPEAT: [u64; 4] = [809, 0, 808, 810];

fn name(i: u64) -> PathName {
    PathName::new(&format!("p{i:05}")).unwrap()
}

enum Side {
    Base,
    Ours,
    Theirs,
}

// Ours changes the first line, theirs the last. The many unrelated
// names share one inode on base and theirs, separate inodes on ours.
// The final group has the opposite arrangement.
fn root(pool: &Pool, side: Side, before: u64) -> FilesystemRootId {
    let meta = |mode| {
        InodeMetadata::Inline(PortableMetadata {
            mode,
            mtime_seconds: 1,
            mtime_nanoseconds: 0,
        })
    };
    let mut inodes = vec![InodeUpdate {
        serial: 1,
        value: InodeValue {
            kind: InodeKind::Directory,
            namespace_ref_count: 1,
            metadata_root: meta(0o755),
            content_root: ObjectId::from_bytes(&[0; 32]).unwrap(),
        },
    }];
    let mut changes = vec![];
    let file = |text: &str| {
        Timing::disabled("file", |t| {
            construct_bytes(
                POLICY,
                &POLICY.capacities(),
                text.as_bytes(),
                &mut pool.clone(),
                t.child("write"),
            )
        })
        .0
        .unwrap()
        .root
    };
    let plain = file(match side {
        Side::Base | Side::Theirs => "x\ny\nz\n",
        Side::Ours => "ours\ny\nz\n",
    });
    let tags = (0..before)
        .map(|_| None)
        .chain((0..DISTINCT).chain(REPEAT).map(Some));
    for (i, tag) in (0u64..).zip(tags) {
        let serial = match side {
            Side::Base | Side::Theirs => 2 + i.saturating_sub(before - 1),
            Side::Ours => 100_000 + i.min(before),
        };
        changes.push((name(i), Some(serial)));
        if serial == inodes.last().unwrap().serial {
            continue;
        }
        let content_root = match (&side, tag) {
            (Side::Theirs, None) => file("x\ny\nprefix\n"),
            (Side::Theirs, Some(tag)) => file(&format!("x\ny\n{tag}\n")),
            _ => plain,
        };
        inodes.push(InodeUpdate {
            serial,
            value: InodeValue {
                kind: InodeKind::RegularFile,
                namespace_ref_count: 1,
                metadata_root: meta(0o644),
                content_root,
            },
        });
    }
    let new: Vec<_> = inodes.iter().map(|entry| entry.serial).collect();
    let input = FilesystemInput {
        base: None,
        scope: scope_for_seed([0x5a; 32]),
        root_serial: 1,
        directories: &[DirectoryUpdate { parent: 1, changes }],
        inodes: &inodes,
        new_inodes: &new,
        resources: FilesystemResources {
            maximum_pending_records: 1 << 20,
            ..Default::default()
        },
    };
    build_filesystem(
        &mut FilesystemObjects::new(pool, &mut pool.clone()),
        &input,
        None,
    )
    .unwrap()
    .root
}

#[test]
fn late_assignments_reuse_links_across_the_record_boundary() {
    // Exercise the same promotion after a large run of unrelated replacements.
    check_assignments(24_000);
}

#[test]
fn early_assignments_reuse_links_across_the_record_boundary() {
    check_assignments(1);
}

fn check_assignments(before: u64) {
    let directory = Temp::new("merge-assign");
    let mut records = MergeScratch::local(directory.path().to_owned()).begin(RESIDENT_BYTES);
    let pool = Pool::default();
    let input = MergeInput {
        base: root(&pool, Side::Base, before),
        ours: root(&pool, Side::Ours, before),
        theirs: root(&pool, Side::Theirs, before),
        labels: ["ours", "theirs"],
        rules_from: RulesFrom::Ours,
        reuse_rules: None,
        policy: POLICY,
        capacities: &POLICY.capacities(),
        hints: None,
        decide_from: WalkSide::Smaller,
        bound: None,
    };
    // The first 809 pairs fit in one backing batch. The next forces promotion.
    // Then insert a new value and reuse carriers from before, at and after it.
    let mut serials = FRESH..;
    let merged = Timing::disabled("merge", |t| {
        merge_roots(
            &pool,
            &mut pool.clone(),
            &input,
            &mut || Ok(serials.next().unwrap()),
            Some(&mut records),
            t,
        )
    })
    .0
    .unwrap();
    assert!(merged.conflicts.is_empty());
    assert_eq!(serials.next(), Some(FRESH + DISTINCT));
    let tree = TreeTable::open(&pool, merged.root).unwrap();
    for (index, slot) in (0..DISTINCT).chain(REPEAT).enumerate() {
        let file = tree.lookup(&pool, 1, &name(before + index as u64)).unwrap();
        assert_eq!(file, Some(FRESH + slot));
        assert!(tree.value(&pool, FRESH + slot).unwrap().is_some());
    }
    // The bounded route holds the records in memory. Both walks must
    // assign the same serials, producing the same canonical root.
    let reference = MergeInput {
        decide_from: WalkSide::Ours,
        bound: Some(100_000),
        ..input
    };
    let mut fresh = FRESH..;
    let resident = Timing::disabled("resident", |t| {
        merge_roots(
            &pool,
            &mut pool.clone(),
            &reference,
            &mut || Ok(fresh.next().unwrap()),
            None,
            t,
        )
    })
    .0
    .unwrap();
    assert!(resident.conflicts.is_empty());
    assert_eq!(merged.root, resident.root);
    records.end();
}
