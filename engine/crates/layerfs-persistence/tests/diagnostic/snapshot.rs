//! Real WAL snapshots across concurrent publication and removal.
use crate::support;

use layerfs_content::{encode_whole_file_payload, FinalizedObject, ObjectRole};
use layerfs_history::{HistoryCatalog, HistoryCatalogConfig, StackInitialization};
use layerfs_persistence::{
    diagnostic::{Observation, Options, Outcome},
    PersistenceConfig, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::{Storage, StoragePolicy};

fn authority() -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: b"doctor-snapshot".to_vec(),
        cursor_key: [71; 32],
        incarnation: 7,
    }
}
fn create(path: &std::path::Path) -> SqliteHandles {
    SqliteHandles::create(
        PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &authority(),
    )
    .unwrap()
}
fn reader(path: &std::path::Path) -> SqliteHandles {
    let a = authority();
    SqliteHandles::open_diagnostic(path, &a.binding_key, a.cursor_key).unwrap()
}
fn put(writer: &SqliteHandles, n: usize) {
    // More than one 8 MiB content window, even though this fixture's
    // object count fits in the larger locator batch.
    let mut random = n as u32 + 1;
    let mut bytes = vec![0; 126 * 1024];
    for chunk in bytes.chunks_exact_mut(4) {
        random ^= random << 13;
        random ^= random >> 17;
        random ^= random << 5;
        chunk.copy_from_slice(&random.to_le_bytes());
    }
    let storage = Storage::new(writer.storage.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    save.accept(
        FinalizedObject::new(
            ObjectRole::WholeFile,
            encode_whole_file_payload(&bytes).unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    save.finish().unwrap();
}
fn clean(result: &[Observation]) {
    assert!(
        !result
            .iter()
            .any(|o| matches!(o.outcome, Outcome::Fail | Outcome::Unknown)),
        "{result:?}"
    );
}
fn audit(reader: &SqliteHandles) -> Vec<Observation> {
    let mut result = Vec::new();
    reader
        .diagnose(Options::default(), &mut |o| result.push(o))
        .unwrap();
    clean(&result);
    result
}
fn project(writer: &SqliteHandles, n: u8) {
    use layerfs_content::{
        filesystem::{
            scope_for_seed,
            tree::{
                attribute::PortableMetadata,
                directory::{encode_directory_page, DirectoryPage},
                inode::{encode_inode_page, InodePage},
            },
            FilesystemRoot,
        },
        inode_leaf::{InodeKind, InodeMetadata, InodeValue},
    };
    let storage = Storage::new(writer.storage.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let directory = FinalizedObject::new(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf { entries: vec![] }).unwrap(),
    )
    .unwrap();
    let directory_id = directory.id();
    save.accept(directory).unwrap();
    let inode = FinalizedObject::new(
        ObjectRole::InodeLeaf,
        encode_inode_page(&InodePage::Leaf {
            entries: vec![(
                1,
                InodeValue {
                    kind: InodeKind::Directory,
                    namespace_ref_count: 0,
                    content_root: directory_id,
                    metadata_root: InodeMetadata::Inline(PortableMetadata {
                        mode: 0o755,
                        mtime_seconds: 0,
                        mtime_nanoseconds: 0,
                    }),
                },
            )],
        })
        .unwrap(),
    )
    .unwrap()
    .with_references(vec![directory_id]);
    let inode_id = inode.id();
    save.accept(inode).unwrap();
    let scope = scope_for_seed([n; 32]);
    let root = FilesystemRoot::new(
        layerfs_content::filesystem::root::profile_id(),
        scope,
        1,
        inode_id,
    )
    .unwrap();
    let object = FinalizedObject::new(ObjectRole::FilesystemRoot, root.encode().unwrap())
        .unwrap()
        .with_references(vec![inode_id]);
    let root_id = object.id();
    save.accept(object).unwrap();
    save.finish().unwrap();
    writer
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: support::stack(n),
            name: support::name(&format!("project-{n}")),
            scope: scope.object(),
            profile: root.profile(),
            genesis_root: root_id,
        })
        .unwrap();
}
fn summary(result: &[Observation], id: &str, prefix: &str) {
    assert!(
        result
            .iter()
            .any(|o| o.id == id && o.message.starts_with(prefix)),
        "{result:?}"
    );
}

#[test]
fn concurrent_project_removal_preserves_pinned_history_and_retained_content() {
    let temp = support::Temp::new("doctor-remove-snapshot");
    let path = temp.join("store.sqlite");
    let writer = create(&path);
    project(&writer, 1);
    project(&writer, 2);
    let reader = reader(&path);
    let before = reader.diagnostics().unwrap();
    let mut result = Vec::new();
    reader
        .diagnose(Options::default(), &mut |o| {
            if o.id == "store.snapshot" {
                support::delete_project_rows(&path, support::stack(1));
            }
            result.push(o);
        })
        .unwrap();
    clean(&result);
    summary(&result, "store.namespace.summary", "2 historical");
    assert!(writer
        .history
        .layer_stack(support::stack(1))
        .unwrap()
        .is_none());
    summary(&audit(&reader), "store.namespace.summary", "1 historical");
    let after = reader.diagnostics().unwrap();
    assert_eq!(after.write_transactions, before.write_transactions);
    assert_eq!(after.write_commits, before.write_commits);
}

#[test]
fn publication_between_inventory_windows_is_excluded_from_both_scans() {
    let temp = support::Temp::new("doctor-paging-snapshot");
    let path = temp.join("store.sqlite");
    let writer = create(&path);
    for n in 0..70 {
        put(&writer, n);
    }
    let reader = reader(&path);
    let mut windows = 0;
    let mut result = Vec::new();
    reader
        .diagnose(Options::default(), &mut |o| {
            if o.id == "store.packs.progress" {
                windows += 1;
                if windows == 2 {
                    put(&writer, 70);
                }
            }
            result.push(o);
        })
        .unwrap();
    assert_eq!(windows, 2);
    clean(&result);
    summary(&result, "store.packs.summary", "70 packs");
    summary(&result, "store.objects.summary", "70 winning");
    summary(&audit(&reader), "store.objects.summary", "71 winning");
}
