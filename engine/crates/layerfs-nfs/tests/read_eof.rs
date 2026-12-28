//! A late attribute observation must not determine the end of an NFS READ.
// The Store fixture uses the Unix daemon and its mount helpers.
#![cfg(unix)]

#[allow(dead_code)]
#[path = "support/client.rs"]
mod client;
#[allow(dead_code)]
#[path = "support/rig.rs"]
mod rig;
#[allow(dead_code)]
#[path = "support/spy.rs"]
mod spy;

use client::Client;
use layerfs_content::{filesystem::PathName, ContentError, ObjectId};
use layerfs_overlay::READ_WINDOW;
use layerfs_store_service::store::PortError;
use layerfs_vfs::SiblingReads;
use std::{
    fs,
    net::TcpListener,
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};

const UID: u32 = 501;
const GID: u32 = 20;
const FILE_SYNC: u32 = 2;

#[test]
fn an_acknowledged_append_is_read_even_after_an_older_getattr_arrives() {
    let path = std::env::temp_dir().join(format!("layerfs-nfs-read-eof-{}", std::process::id()));
    let source = path.join("source");
    fs::create_dir_all(&source).unwrap();
    let original = vec![b'a'; READ_WINDOW];
    fs::write(source.join("file"), &original).unwrap();
    let rig = rig::Rig::new(&source, &path.join("work"), Duration::from_secs(30));
    let watch = Arc::new(spy::Watch::default());
    let services = Arc::new(spy::Spy {
        inner: Arc::new(layerfs_daemon::Mounted(rig.bound.clone())),
        watch: watch.clone(),
    });
    let server = rig.export_services(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        services,
        UID,
        GID,
        false,
    );
    let address = server.local_addr();
    let mut writer = Client::connect(address, UID, GID);
    writer.wire = Some(watch.wire.clone());
    let root = writer.mnt("/");
    let (handle, stat) = writer.lookup(&root, b"file").unwrap();
    let old_end = READ_WINDOW as u64;
    assert_eq!(stat.size, old_end);
    // Both a current overlay row and a writable descriptor already exist.
    assert_eq!(writer.write(&handle, 0, &original[..1]).unwrap().0, 1);

    let (observed, old_stat_observed) = mpsc::channel();
    let (resume, wait_for_append) = mpsc::channel();
    *watch.pause_getattr.lock().unwrap() = Some(spy::PauseGetattr {
        serial: client::serial(&handle),
        observed,
        resume: wait_for_append,
    });
    let old = {
        let handle = handle.clone();
        thread::spawn(move || Client::connect(address, UID, GID).getattr(&handle).unwrap())
    };
    old_stat_observed
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    let tail = b"acknowledged append";
    let (written, committed, _, wcc) = writer.write(&handle, old_end, tail).unwrap();
    assert_eq!((written, committed), (tail.len() as u32, FILE_SYNC));
    let new_end = old_end + tail.len() as u64;
    assert_eq!(wcc.after.unwrap().size, new_end);
    resume.send(()).unwrap();
    assert_eq!(old.join().unwrap().size, old_end);

    assert_eq!(
        writer.read(&handle, old_end, 1).unwrap(),
        (tail[..1].to_vec(), false),
        "the old size must not hide the acknowledged bytes"
    );
    let (bytes, eof) = writer.read(&handle, 0, READ_WINDOW as u32).unwrap();
    assert_eq!(bytes, original);
    assert!(!eof, "a full window at the old size is not EOF");
    let (bytes, eof) = writer.read(&handle, 0, 2 * READ_WINDOW as u32).unwrap();
    assert_eq!(bytes[..READ_WINDOW], original);
    assert_eq!(bytes[READ_WINDOW..], *tail);
    assert!(eof);
    for (offset, count, eof) in [(old_end, 0, false), (new_end, 0, true), (u64::MAX, 1, true)] {
        assert_eq!(
            writer.read(&handle, offset, count).unwrap(),
            (Vec::new(), eof)
        );
    }

    drop(writer);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn a_resident_inherited_read_keeps_the_files_full_logical_length() {
    let path =
        std::env::temp_dir().join(format!("layerfs-nfs-resident-eof-{}", std::process::id()));
    let source = path.join("source");
    fs::create_dir_all(&source).unwrap();
    let contents = b"a small inherited file";
    fs::write(source.join("file"), contents).unwrap();
    let rig = rig::Rig::new(&source, &path.join("work"), Duration::from_secs(30));
    let absent = ObjectId::for_bytes(b"absent sibling fixture");
    {
        let operation = rig.bound.operation().unwrap();
        let base = operation.workspace().base().unwrap();
        let present = base
            .child(
                base.root().root_inode().serial(),
                &PathName::new("file").unwrap(),
            )
            .unwrap()
            .value
            .content_root;
        let results = operation.ports().read_siblings(&[present, absent]).unwrap();
        assert!(results[0].is_ok());
        assert!(matches!(results[1], Err(ContentError::MissingObject)));
        assert!(operation.ports().failure().unwrap().is_none());
    }
    {
        let operation = rig.bound.operation().unwrap();
        assert!(matches!(
            operation.ports().read_siblings(&[absent]),
            Err(ContentError::MissingObject)
        ));
        let retained = operation.ports().failure().unwrap();
        assert!(matches!(
            retained.as_deref(),
            Some(PortError::Storage(layerfs_storage::StorageError::ObjectMissing(id))) if *id == absent
        ));
    }

    let server = rig.serve(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID);
    let mut reader = Client::connect(server.local_addr(), UID, GID);
    let root = reader.mnt("/");
    let (handle, _) = reader.lookup(&root, b"file").unwrap();

    // The first partial read fills the cache. A subsequent inherited window
    // can reply from memory; EOF still comes from the whole file's length.
    assert_eq!(
        reader.read(&handle, 0, 2).unwrap(),
        (contents[..2].to_vec(), false)
    );
    assert_eq!(
        reader.read(&handle, 0, 2).unwrap(),
        (contents[..2].to_vec(), false)
    );
    assert_eq!(
        reader.read(&handle, 2, 4096).unwrap(),
        (contents[2..].to_vec(), true)
    );

    drop(reader);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(path).unwrap();
}
