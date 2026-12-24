//! The locate of many identities: each stored one once, in identity order and
//! in one statement, and few statement texts whatever number is demanded, so
//! a connection finds its statement prepared and keeps few of them.
use crate::support;
use layerfs_content::{
    inode_leaf::{
        encode_inode_value, InodeKind, InodeLeaf, InodeLeafRow, InodeValue, LEAF_ROW_BYTES,
    },
    FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    internals::locate_width, PersistenceConfig, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::{
    policy::READ_OBJECT_LIMIT,
    port::{PackPersistence, PersistenceError},
    Storage, StoragePolicy,
};
use support::Temp;

fn create(path: &std::path::Path) -> SqliteHandles {
    SqliteHandles::create(
        PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: b"locations".to_vec(),
            incarnation: 1,
            cursor_key: [74; 32],
        },
    )
    .unwrap()
}
fn leaf(serial: u64) -> FinalizedObject {
    let root = ObjectId::for_bytes(&serial.to_le_bytes());
    let value = encode_inode_value(InodeValue {
        kind: InodeKind::RegularFile,
        namespace_ref_count: 1,
        content_root: root,
        metadata_root: layerfs_content::object::inode_leaf::InodeMetadata::Root(root),
    });
    let leaf = InodeLeaf {
        subtree_bytes: LEAF_ROW_BYTES as u64,
        rows: vec![InodeLeafRow { serial, value }],
    };
    FinalizedObject::new(ObjectRole::InodeLeaf, leaf.encode().unwrap()).unwrap()
}
fn stored(handles: &SqliteHandles, count: u64) -> Vec<ObjectId> {
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let objects: Vec<_> = (1..=count).map(leaf).collect();
    let ids = objects.iter().map(|object| object.id()).collect();
    for object in objects {
        save.accept(object).unwrap();
    }
    save.finish().unwrap();
    ids
}

#[test]
fn few_statement_texts_serve_every_number_of_identities() {
    let widths: std::collections::BTreeSet<_> = (1..=READ_OBJECT_LIMIT)
        .map(|count| {
            let width = locate_width(count, READ_OBJECT_LIMIT);
            assert!((count..=READ_OBJECT_LIMIT).contains(&width), "{count}");
            assert!(width - count <= count / 4, "{count} is widened to {width}");
            width
        })
        .collect();
    assert_eq!(widths.len(), 44);
    // Never more than one statement may name.
    assert_eq!(locate_width(300, 310), 310);
}

#[test]
fn any_number_of_identities_is_located_in_one_statement() {
    let temp = Temp::new("locations-widths");
    let handles = create(&temp.join("store.sqlite"));
    let ids = stored(&handles, 300);
    for count in 1..=ids.len() {
        // Out of order, one twice, and with one nothing is stored under.
        let mut demand = ids[..count].to_vec();
        demand.push(ids[count / 2]);
        demand.insert(0, ObjectId::for_bytes(b"absent"));
        let before = handles.storage.diagnostics().unwrap();
        let mut found = Vec::new();
        handles.storage.locate(&demand, &mut found).unwrap();
        let after = handles.storage.diagnostics().unwrap();
        let mut expected = ids[..count].to_vec();
        expected.sort_unstable();
        let found: Vec<_> = found.iter().map(|row| row.location.object_id).collect();
        assert_eq!(found, expected, "{count}");
        assert_eq!(after.statements - before.statements, 1, "{count}");
        assert_eq!(after.fullscan_steps - before.fullscan_steps, 0, "{count}");
    }
}

#[test]
fn a_located_row_is_the_same_alone_and_among_others() {
    let temp = Temp::new("locations-rows");
    let handles = create(&temp.join("store.sqlite"));
    let ids = stored(&handles, 40);
    let mut together = Vec::new();
    handles.storage.locate(&ids, &mut together).unwrap();
    let mut alone = Vec::new();
    for row in &together {
        let mut found = Vec::new();
        let id = row.location.object_id;
        handles.storage.locate(&[id], &mut found).unwrap();
        alone.append(&mut found);
    }
    assert_eq!(together.len(), ids.len());
    assert_eq!(alone, together);
    assert!(together.iter().all(|row| {
        row.location.role == ObjectRole::InodeLeaf && row.location.pack_id == row.pack.pack_id
    }));
}

#[test]
fn a_demand_past_the_bound_is_refused_before_any_statement() {
    let temp = Temp::new("locations-bound");
    let handles = create(&temp.join("store.sqlite"));
    let ids: Vec<_> = (0..=READ_OBJECT_LIMIT as u64)
        .map(|n| ObjectId::for_bytes(&n.to_le_bytes()))
        .collect();
    let before = handles.storage.diagnostics().unwrap();
    let refused = handles.storage.locate(&ids, &mut Vec::new());
    assert!(matches!(refused, Err(PersistenceError::Malformed)));
    let after = handles.storage.diagnostics().unwrap();
    assert_eq!(after.statements - before.statements, 0);
}
