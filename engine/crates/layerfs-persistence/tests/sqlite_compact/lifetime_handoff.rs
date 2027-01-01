//! Compact consuming handoff, retained-handle refusal and paused-publisher
//! Store S custody (`#### Protect a late publisher` opener-level proof).
#![cfg(any(target_os = "macos", target_os = "linux"))]

use super::compact::{
    create_store, filesystem_root, generation, initialize, located, op_path, reopen, request,
    whole_file,
};
use crate::support;
use layerfs_content::{encode_whole_file_payload, FinalizedObject, ObjectRole};
use layerfs_history::HistoryError;
use layerfs_persistence::{compact_op_status, CompactPath, Lifetime, LifetimeError, SqliteHandles};
use layerfs_storage::Storage;
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

fn object_bytes(handles: &SqliteHandles, id: layerfs_content::ObjectId) -> Vec<u8> {
    let storage = Storage::new(handles.storage.clone()).unwrap();
    storage
        .reader()
        .unwrap()
        .read_objects(&[id])
        .unwrap()
        .into_iter()
        .next()
        .expect("one object")
}

fn save_blob(handles: &SqliteHandles, bytes: &[u8]) -> layerfs_content::ObjectId {
    let object = FinalizedObject::new(
        ObjectRole::WholeFile,
        encode_whole_file_payload(bytes).unwrap(),
    )
    .unwrap();
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let id = object.id();
    save.accept(object).unwrap();
    save.finish().unwrap();
    id
}

fn dead_store_with_live_root() -> (
    support::Temp,
    SqliteHandles,
    std::path::PathBuf,
    layerfs_content::ObjectId,
) {
    let (temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    for i in 0..16u8 {
        let _ = whole_file(&handles, &format!("dead pack payload {i}").into_bytes());
    }
    (temp, handles, path, live)
}

#[test]
fn cached_close_and_retained_handle_refuse_then_close_compacts() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    // Retained `Arc<StorageProvider>` clone keeps Session alive after `handles` moved in.
    let (_t1, handles1, p1, _l1) = dead_store_with_live_root();
    let before1 = generation(&handles1);
    let keep_storage = handles1.storage.clone();
    let err = handles1.compact(&request(31)).unwrap_err();
    assert!(
        matches!(err, HistoryError::Busy),
        "retained Storage Arc refuses before effects: {err:?}"
    );
    assert!(!op_path(&p1).exists(), "refused run leaves no op record");
    assert_eq!(
        generation(&reopen(&p1)),
        before1,
        "refused run did not rebuild"
    );
    assert!(
        matches!(Lifetime::removal_exclusive(&p1), Err(LifetimeError::Busy)),
        "retained storage clone still holds Store S so removal X is Busy while clone lives"
    );
    drop(keep_storage);
    let r1 = reopen(&p1).compact(&request(32)).unwrap();
    assert_eq!(
        r1.path,
        CompactPath::Rebuild,
        "compact succeeds once retained handle closes"
    );

    // `SqliteHandles::close()` closes admission only; physical Session still blocks.
    let (_t2, handles2, p2, live2) = dead_store_with_live_root();
    drop(handles2);
    let cached = reopen(&p2);
    cached.close();
    let err2 = reopen(&p2).compact(&request(33)).unwrap_err();
    assert!(
        matches!(err2, HistoryError::Busy),
        "Session S persists across admission close: {err2:?}"
    );
    drop(cached);
    let r2 = reopen(&p2).compact(&request(34)).unwrap();
    assert_eq!(r2.path, CompactPath::Rebuild);
    let final_h = reopen(&p2);
    assert!(
        located(&final_h, live2),
        "reachable object survives after close and compact"
    );
    drop(final_h);
}

#[test]
fn paused_publisher_after_save_blocks_compact_until_close() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path, live) = dead_store_with_live_root();
    let live_bytes = object_bytes(&handles, live);
    drop(handles); // compact opens its own handle below.

    let (saved_tx, saved_rx) = mpsc::channel::<layerfs_content::ObjectId>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let worker_path = path.clone();
    let worker = std::thread::spawn(move || {
        let worker_handles = layerfs_persistence::SqliteHandles::open_writable(
            layerfs_persistence::PersistenceConfig::sqlite(&worker_path)
                .with_sqlite_profile(layerfs_persistence::SqlitePersistenceProfile::Normal),
            b"sqlite-compact-test-binding",
            [71; 32],
        )
        .unwrap();
        // Save objects after holder registration, then release the intent row so
        // no admission entry is held when the worker pauses.
        let extra = save_blob(&worker_handles, b"objects saved before publisher pause");
        // Close admission only: physical `Session` remains open (Store S held).
        worker_handles.close();
        saved_tx.send(extra).map_err(|_| ()).unwrap();
        // Bounded wait: never outlives 20 s even if main thread panics.
        let _ = release_rx.recv_timeout(Duration::from_secs(20));
        drop(worker_handles);
    });

    let saved_id = saved_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("publisher saved objects and paused");
    let before = {
        let reader = reopen(&path);
        let g = generation(&reader);
        assert!(
            located(&reader, saved_id),
            "publisher's saved object row is in Store"
        );
        assert!(located(&reader, live));
        drop(reader);
        g
    };

    // Compact attempts destructive rebuild (dead packs > 10%), drops its own S,
    // and is refused `Busy` by the paused publisher's Store S on `Session`.
    let refused = reopen(&path).compact(&request(0x61)).unwrap_err();
    assert!(
        matches!(refused, HistoryError::Busy),
        "paused publisher blocks Store X with Busy: {refused:?}"
    );
    assert!(
        compact_op_status(&path).is_none(),
        "refused handoff removed op record"
    );
    {
        let reader = reopen(&path);
        assert_eq!(
            generation(&reader),
            before,
            "generation unchanged by refused compact"
        );
        assert_eq!(
            object_bytes(&reader, live),
            live_bytes,
            "live bytes untouched"
        );
        assert!(located(&reader, saved_id));
        drop(reader);
    }

    // Worker closes its physical handles -> compaction succeeds, all reachable data intact.
    release_tx.send(()).unwrap();
    worker.join().unwrap();
    let receipt = reopen(&path).compact(&request(0x62)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_after, before + 1);
    let after = reopen(&path);
    assert_eq!(
        object_bytes(&after, live),
        live_bytes,
        "committed root bytes intact after rebuild"
    );
    assert!(located(&after, live));
    assert!(layerfs_persistence::read_heads(&path).is_ok());
}

#[test]
fn paused_publisher_process_kill_frees_compact_lock() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    const CHILD_ENV: &str = "LAYERFS_TEST_PAUSED_PUB_CHILD";
    if let Ok(db) = std::env::var(CHILD_ENV) {
        let db_path = Path::new(&db);
        let handles = layerfs_persistence::SqliteHandles::open_writable(
            layerfs_persistence::PersistenceConfig::sqlite(db_path)
                .with_sqlite_profile(layerfs_persistence::SqlitePersistenceProfile::Normal),
            b"sqlite-compact-test-binding",
            [71; 32],
        )
        .unwrap();
        // Object save (`Save::finish`) completed; publisher stays paused with Session open.
        let _id = save_blob(&handles, b"subprocess publisher object saved then paused");
        println!("PUB_SAVED");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        drop(handles);
        return;
    }

    let (_temp, handles, path, live) = dead_store_with_live_root();
    let live_bytes = object_bytes(&handles, live);
    drop(handles.seal().unwrap()); // close cleanly so child opens the Store alone.

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "lifetime_handoff::paused_publisher_process_kill_frees_compact_lock",
            "--nocapture",
        ])
        .env(CHILD_ENV, &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let stdout = child.stdout.take().unwrap();
    let (line_tx, line_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) if line.trim_end() == "PUB_SAVED" => {
                    let _ = line_tx.send("PUB_SAVED".to_owned());
                    break;
                }
                Ok(_) => {}
            }
        }
    });
    let line = line_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("child publisher saved and signaled");
    assert_eq!(line, "PUB_SAVED");

    let refused = reopen(&path).compact(&request(0x72)).unwrap_err();
    assert!(
        matches!(refused, HistoryError::Busy),
        "paused subprocess publisher blocks Store X with Busy: {refused:?}"
    );
    assert_eq!(
        child.try_wait().unwrap(),
        None,
        "publisher still alive and paused after Busy refusal"
    );

    // Kill the paused publisher's process: kernel releases its Store S at once.
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert!(!status.success());
    let _ = pid;

    let receipt = reopen(&path).compact(&request(0x73)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    let after = reopen(&path);
    assert_eq!(
        object_bytes(&after, live),
        live_bytes,
        "committed object bytes intact after kill + compact"
    );
    assert!(located(&after, live));
    assert!(layerfs_persistence::read_heads(&path).is_ok());
}
