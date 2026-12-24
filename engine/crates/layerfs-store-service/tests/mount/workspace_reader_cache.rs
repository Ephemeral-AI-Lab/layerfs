//! A pooled reader keeps its storage caches across the demands it serves: a
//! repeated object or length demand is answered from the pack bodies and
//! decoded groups an earlier demand read, with no statement and identical
//! bytes — across remounts too while it stays pooled. The Store's control
//! reader keeps none, and a fresh Store's pool starts empty.
use crate::support;

use layerfs_content::{object::inode_leaf::InodeKind, AuthenticatedObjects, ObjectId};
use layerfs_history::WorkspaceId;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::{
    filesystem::text::window,
    store::{Store, StorePorts},
};
use std::sync::Arc;
use support::Fixture;

const FILES: usize = 120;

fn seed_files(source: &std::path::Path) -> usize {
    for f in 0..FILES {
        let dir = source.join(format!("d{}", f % 4));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("f{f:03}.txt")),
            format!("file {f}\n").repeat(1 + f % 37),
        )
        .unwrap();
    }
    FILES + 4
}

fn roots_and_control(store: &Arc<Store>) -> (ObjectId, Vec<ObjectId>, Arc<StorePorts>) {
    let args = SdkValue::map([
        ("project", SdkValue::text("installed")),
        ("branch", SdkValue::text("main")),
    ]);
    let (stack, control, snap) =
        layerfs_store_service::families::args::snapshot(store, &args).unwrap();
    let mut roots = Vec::new();
    window::walk(&control, &snap, "/", |_, entry| {
        if entry.value.kind == InodeKind::RegularFile {
            roots.push(entry.value.content_root);
        }
        Ok(true)
    })
    .unwrap();
    (stack.scope, roots, control)
}

#[test]
fn a_pooled_reader_keeps_its_caches_across_demands_and_remounts() {
    let fixture = Fixture::new("workspace-reader-cache", seed_files);
    let store = &fixture.service.store;
    let (scope, roots, control) = roots_and_control(store);
    assert_eq!(roots.len(), FILES);
    let expected = control.read_canonical_batch(&roots).unwrap();
    let lengths = control.file_lengths(&roots).unwrap();
    let statements = || fixture.work().statements;

    // The control reader keeps nothing: the same demand reads packs again.
    let before = statements();
    assert_eq!(control.read_canonical_batch(&roots).unwrap(), expected);
    assert!(statements() > before, "the control reader read again");

    let workspace = WorkspaceId::from_authority([7; 32]).unwrap();
    store.mount_reader(workspace).unwrap();
    let ports = store.ports_for(scope, workspace);
    assert_eq!(ports.read_canonical_batch(&roots).unwrap(), expected);
    // Later demands borrow the same warm pooled reader, which kept its caches.
    let before = statements();
    assert_eq!(ports.read_canonical_batch(&roots).unwrap(), expected);
    assert_eq!(ports.file_lengths(&roots).unwrap(), lengths);
    assert_eq!(statements(), before, "kept caches answered both demands");

    // Closed and mounted again while pooled, the reader keeps what it cached.
    store.close_reader(workspace).unwrap();
    store.mount_reader(workspace).unwrap();
    let ports_after = store.ports_for(scope, workspace);
    let before = statements();
    assert_eq!(ports_after.read_canonical_batch(&roots).unwrap(), expected);
    assert_eq!(ports_after.file_lengths(&roots).unwrap(), lengths);
    assert_eq!(
        statements(),
        before,
        "the pooled reader kept its caches across remount"
    );
    store.close_reader(workspace).unwrap();
    drop((ports, ports_after, control));
    fixture.cleanup();

    // A fresh Store starts with an empty pool and no kept reads.
    let fresh = Fixture::new("workspace-reader-cache-fresh", seed_files);
    let (fresh_scope, fresh_roots, fresh_control) = roots_and_control(&fresh.service.store);
    let fresh_expected = fresh_control.read_canonical_batch(&fresh_roots).unwrap();
    let fresh_workspace = WorkspaceId::from_authority([7; 32]).unwrap();
    fresh.service.store.mount_reader(fresh_workspace).unwrap();
    let fresh_ports = fresh.service.store.ports_for(fresh_scope, fresh_workspace);
    let before = fresh.work().statements;
    assert_eq!(
        fresh_ports.read_canonical_batch(&fresh_roots).unwrap(),
        fresh_expected
    );
    assert!(
        fresh.work().statements > before,
        "a fresh pool reader starts empty"
    );
    fresh.service.store.close_reader(fresh_workspace).unwrap();
    drop((fresh_ports, fresh_control));
    fresh.cleanup();
}
