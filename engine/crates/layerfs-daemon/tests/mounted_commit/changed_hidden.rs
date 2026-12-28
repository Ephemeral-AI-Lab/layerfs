//! Real kernel mount: `backend.daemon.workspace.list_changed` never lists a
//! whiteout its own bind wrote over a `project.hide_path` hidden path as a
//! user change (#1699): the marker asked for the absence, the saved tree
//! still holds the bytes, and the next Commit records the deletion the
//! marker asked for. A deletion a user made beside a hidden path is still
//! listed, and a path made again under a hidden name is an addition.
#![cfg(target_os = "linux")]
use crate::installed;
use crate::mounted;
use layerfs_history::{
    ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig, HistoryName, LayerStackId,
    NodeId, PathRemovalRequest,
};
use layerfs_persistence::{
    PersistenceConfig, SqliteAcquisitionSchema, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_protocol::daemon::{Reply, Request};
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_storage::{Storage, StoragePolicy};
use layerfs_store_service::{
    history::gc_admission::project_removal, store::open::open_store_observed,
};
use mounted::Harness;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// `installed::Fixture::built` whose source also gets one hidden path and a
/// committed `main` Branch that hides it, so a mount of that Branch binds
/// with the whiteout its bind materializes (#1699).
fn fixture_hidden(label: &str, hidden: &str) -> installed::Fixture {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let directory = std::env::temp_dir().join(format!(
        "layerfs-installed-{}-{}-{label}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&directory).unwrap();
    let store_directory = directory.join("store");
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&store_directory)
            .unwrap();
    }
    #[cfg(not(unix))]
    std::fs::create_dir(&store_directory).unwrap();
    let source = directory.join("source");
    std::fs::create_dir(&source).unwrap();
    let count = {
        for n in 0..8 {
            std::fs::write(source.join(format!("file-{n:06}")), installed::bytes(n)).unwrap();
        }
        std::fs::write(source.join(hidden), b"kept bytes\n").unwrap();
        9
    };
    let sealed = store_directory.join("sealed.sqlite");
    let config = PersistenceConfig::sqlite(&sealed)
        .with_sqlite_profile(SqlitePersistenceProfile::Normal)
        .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
    let handles = SqliteHandles::create(
        config.clone(),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: installed::BINDING.to_vec(),
            cursor_key: installed::CURSOR,
            incarnation: 1,
        },
    )
    .unwrap();
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let initialized = layerfs_telemetry::timer::Timing::disabled("installed.init", |timing| {
        layerfs_project::init(
            &storage,
            &handles.history,
            layerfs_project::InitRequest {
                source: &source,
                acquisition: &handles.acquisition,
                stack: LayerStackId::from_authority([23; 16]),
                name: HistoryName::new("installed").unwrap(),
                scope_seed: [31; 32],
                deadline: Instant::now() + Duration::from_secs(10),
            },
            timing,
        )
    })
    .0
    .unwrap();
    assert_eq!(initialized.entries, count as u64 + 1);
    let branch = layerfs_history::BranchId::from_authority([24; 16]);
    handles
        .history
        .fork(&ForkRequest {
            stack: initialized.stack.id,
            branch,
            name: HistoryName::new("main").unwrap(),
            source: ForkSource::Layer(initialized.stack.head_layer),
        })
        .unwrap();
    // `project.hide_path` through the catalog directly: the marker is one
    // transaction, and this Store is the caller's own, unwitnessed. The
    // checked node is the Branch head, as `project.hide_path` checks it.
    let record = handles
        .history
        .branch(branch)
        .unwrap()
        .expect("fresh main Branch");
    let head = record
        .head_commit
        .map_or(NodeId::Layer(record.base_layer), NodeId::Commit);
    let heads = [head];
    let intent = project_removal(&initialized.stack);
    handles
        .history
        .gc_remove_path(
            &PathRemovalRequest {
                stack: initialized.stack.id,
                path: hidden.as_bytes().to_vec(),
                removed_ms: 0,
            },
            &heads,
            &intent,
        )
        .expect("hide_path on the fresh Store");
    drop(storage);
    let sealed = handles.seal().unwrap();
    let installed = store_directory.join("store.sqlite");
    std::fs::copy(sealed.path, &installed).unwrap();
    std::fs::remove_dir_all(source).unwrap();
    std::fs::remove_file(&config.path).unwrap();
    installed::Fixture {
        directory,
        config: PersistenceConfig {
            path: installed,
            ..config
        },
        branch,
        count,
    }
}

fn call(harness: &Harness, directory: &str) -> Reply {
    harness
        .service
        .execute_control(&Request::Sdk(SdkCall {
            method: "backend.daemon.workspace.list_changed".into(),
            args: SdkValue::map([("path", SdkValue::text(directory))]),
        }))
        .unwrap()
        .reply
}

fn listed(harness: &Harness, directory: &str) -> Vec<(Option<String>, Option<String>)> {
    let Reply::Sdk(answer) = call(harness, directory) else {
        panic!("list_changed was not answered");
    };
    let Some(SdkValue::List(entries)) = answer.get("entries") else {
        panic!("{answer:?}");
    };
    (entries.iter())
        .map(|entry| {
            (
                entry.get_text("path").map(str::to_owned),
                entry.get_text("change").map(str::to_owned),
            )
        })
        .collect()
}

/// A fresh mount of a Branch that hides a path lists no change for it (#1699),
/// still lists a deletion a user made beside it, and lists a path made again
/// under the hidden name as an addition. A normal unmount then ends cleanly:
/// before the fix the bind's own whiteout was listed `removed`, which refuses
/// an unmount and advises a Commit holding nothing a user wrote.
#[test]
fn a_fresh_mount_does_not_list_a_hidden_path_as_removed() {
    let fixture = fixture_hidden("hidden-not-removed", "keep");
    let opened = open_store_observed(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        64,
        8 * 1024 * 1024,
        layerfs_storage::ReservationBlocks::default(),
    )
    .unwrap();
    let harness = Harness::new(opened.store.clone(), &fixture.directory, fixture.branch);
    let ready = harness.mount(1);

    // The bind materialized the whiteout; nothing a user did yet.
    assert_eq!(listed(&harness, &ready.directory), [], "{ready:?}");

    // A deletion a user made beside the hidden path is still a change.
    std::fs::remove_file(Path::new(&ready.directory).join("file-000001")).unwrap();
    assert_eq!(
        listed(&harness, &ready.directory),
        [(Some("/file-000001".to_owned()), Some("removed".to_owned()))],
        "{ready:?}"
    );

    // A path made again under the hidden name is an addition, not the
    // hidden path returning.
    std::fs::write(Path::new(&ready.directory).join("keep"), b"new bytes\n").unwrap();
    let entries = listed(&harness, &ready.directory);
    assert!(
        entries.contains(&(Some("/keep".to_owned()), Some("added".to_owned()))),
        "{entries:?}"
    );
    // The user's own deletion beside the hidden path is still listed.
    assert!(
        entries.contains(&(Some("/file-000001".to_owned()), Some("removed".to_owned()))),
        "{entries:?}"
    );

    harness.unmount(&ready);
    harness.stop();
    drop(opened);
    fixture.cleanup();
}
