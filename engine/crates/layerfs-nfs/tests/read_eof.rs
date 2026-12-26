//! A late attribute observation must not determine the end of an NFS READ.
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

#[test]
fn read_protocol_error_rollback_u64_overflow_and_mod4_padding() {
    use layerfs_nfs::protocol::xdr::{pad, Writer};
    use layerfs_nfs::TRANSFER_WINDOW;
    use layerfs_overlay::OverlayError;
    use layerfs_vfs::ports::mount::ServiceError;

    fn io_err() -> ServiceError {
        Box::new(std::io::Error::other("injected read_visit io failure"))
    }
    fn stale_err() -> ServiceError {
        Box::new(OverlayError::Stale)
    }
    fn raw_read(c: &mut Client, handle: &[u8], offset: u64, count: u32) -> (u32, Vec<u8>) {
        let mut args = Writer::new();
        args.opaque(handle).u64(offset).u32(count);
        c.nfs(6, &args)
    }
    fn assert_ok_wire(rest: &[u8], expected_bytes: &[u8], expected_eof: bool, label: &str) {
        let total = expected_bytes.len();
        let padding = pad(total);
        assert_eq!(
            rest.len(),
            16 + total + padding,
            "{label}: unexpected READ3resok wire length"
        );
        assert_eq!(&rest[0..4], &0u32.to_be_bytes(), "{label}: post_op_attr");
        assert_eq!(
            &rest[4..8],
            &(total as u32).to_be_bytes(),
            "{label}: count field"
        );
        assert_eq!(
            &rest[8..12],
            &u32::from(expected_eof).to_be_bytes(),
            "{label}: eof field"
        );
        assert_eq!(
            &rest[12..16],
            &(total as u32).to_be_bytes(),
            "{label}: opaque length"
        );
        assert_eq!(
            &rest[16..16 + total],
            expected_bytes,
            "{label}: payload bytes"
        );
        assert!(
            rest[16 + total..].iter().all(|b| *b == 0),
            "{label}: non-zero XDR padding bytes"
        );
    }

    let path =
        std::env::temp_dir().join(format!("layerfs-nfs-read-rollback-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    let source = path.join("source");
    fs::create_dir_all(&source).unwrap();
    // 2 * READ_WINDOW + 3 bytes lets us test two-window reads and all total % 4 cases.
    let contents: Vec<u8> = (0..(2 * READ_WINDOW + 3))
        .map(|i| (i.wrapping_mul(37).wrapping_add(11)) as u8)
        .collect();
    fs::write(source.join("big"), &contents).unwrap();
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
        true,
    );
    let mut reader = Client::connect(server.local_addr(), UID, GID);
    reader.wire = Some(watch.wire.clone());
    let root = reader.mnt("/");
    let (handle, _) = reader.lookup(&root, b"big").unwrap();

    // 1. First window fails -> rollback OK/placeholder header, answer status + post_op_attr(false) only.
    for (make_err, expected_status, label) in [
        (io_err as fn() -> ServiceError, 5u32, "first_window_io"),
        (
            stale_err as fn() -> ServiceError,
            70u32,
            "first_window_stale",
        ),
    ] {
        watch.fail_reads.lock().unwrap().clear();
        watch.fail_reads.lock().unwrap().push_back(Some(make_err));
        let (status, rest) = raw_read(&mut reader, &handle, 0, TRANSFER_WINDOW);
        assert_eq!(status, expected_status, "{label}");
        assert_eq!(
            rest,
            [0, 0, 0, 0],
            "{label}: failure must roll back placeholders and emit only post_op_attr=false"
        );
    }

    // 2. Second window fails after first window succeeded -> short read with eof=false and exact 1st window.
    for (make_err, label) in [
        (io_err as fn() -> ServiceError, "second_window_io"),
        (stale_err as fn() -> ServiceError, "second_window_stale"),
    ] {
        let seen = watch.reads.lock().unwrap().len();
        {
            let mut queue = watch.fail_reads.lock().unwrap();
            queue.clear();
            queue.push_back(None);
            queue.push_back(Some(make_err));
        }
        let (status, rest) = raw_read(&mut reader, &handle, 0, TRANSFER_WINDOW);
        assert_eq!(status, 0, "{label}");
        assert_ok_wire(&rest, &contents[..READ_WINDOW], false, label);
        let attempted = watch.reads.lock().unwrap()[seen..].to_vec();
        assert_eq!(
            attempted,
            vec![
                (0, READ_WINDOW as u32),
                (READ_WINDOW as u64, READ_WINDOW as u32)
            ],
            "{label}: both windows must have been attempted"
        );
    }

    // 3. Past-EOF reads near u64::MAX over TCP: clean empty EOF reply, zero panic.
    for (offset, count, label) in [
        (u64::MAX, 4096, "past_eof_u64_max"),
        (u64::MAX - 3, 16, "past_eof_u64_wrap"),
        (
            u64::MAX - READ_WINDOW as u64,
            TRANSFER_WINDOW,
            "past_eof_near_u64_max",
        ),
        (
            u64::MAX - READ_WINDOW as u64 + 1,
            TRANSFER_WINDOW,
            "past_eof_near_u64_max_plus_1",
        ),
    ] {
        let (status, rest) = raw_read(&mut reader, &handle, offset, count);
        assert_eq!(status, 0, "{label}");
        assert_ok_wire(&rest, &[], true, label);
    }

    // 4. Byte-level wire verification for total % 4 in {0, 1, 2, 3} (single and multi-window).
    for (offset, count, expected_eof, label) in [
        (0u64, 0u32, false, "single_len_0"),
        (0, 1, false, "single_len_1"),
        (0, 2, false, "single_len_2"),
        (0, 3, false, "single_len_3"),
        (0, 4, false, "single_len_4"),
        (0, READ_WINDOW as u32, false, "multi_mod4_0"),
        (0, READ_WINDOW as u32 + 1, false, "multi_mod4_1"),
        (0, READ_WINDOW as u32 + 2, false, "multi_mod4_2"),
        (0, READ_WINDOW as u32 + 3, false, "multi_mod4_3"),
        (
            READ_WINDOW as u64,
            TRANSFER_WINDOW,
            true,
            "multi_eof_mod4_3",
        ),
    ] {
        let end = (offset as usize + count as usize).min(contents.len());
        let (status, rest) = raw_read(&mut reader, &handle, offset, count);
        assert_eq!(status, 0, "{label}");
        assert_ok_wire(&rest, &contents[offset as usize..end], expected_eof, label);
    }

    drop(reader);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn read_into_xdr_rolls_back_partial_second_window_and_stops_on_u64_overflow() {
    use layerfs_nfs::internals::read_into_xdr;
    use layerfs_nfs::protocol::attributes::Status;
    use layerfs_nfs::protocol::xdr::{pad, Reader, Writer};
    use layerfs_nfs::TRANSFER_WINDOW;

    // 1. First window appends partial bytes then fails -> truncate back to `saved`,
    //    preserving prior prefix and writing status + post_op_attr(false) only.
    for (err_status, expected_code) in [(Status::Io, 5u32), (Status::Stale, 70u32)] {
        let mut out = Writer::new();
        out.u32(0x1234_5678);
        let saved = out.len();
        let mut calls = Vec::new();
        read_into_xdr(0, TRANSFER_WINDOW, &mut out, |at, want, buf| {
            calls.push((at, want));
            buf.extend_from_slice(b"partial-first-window");
            Err(err_status)
        });
        assert_eq!(calls, vec![(0, READ_WINDOW as u32)]);
        let bytes = out.into_bytes();
        assert_eq!(bytes.len(), saved + 8);
        let mut r = Reader::new(&bytes);
        assert_eq!(r.u32(), Ok(0x1234_5678));
        assert_eq!(r.u32(), Ok(expected_code));
        assert_eq!(r.bool(), Ok(false));
        assert_eq!(r.remaining(), 0);
    }

    // 2. First window fills READ_WINDOW (non-EOF), second window appends partial
    //    bytes into `buf` and then fails -> `out.truncate(before)` discards the
    //    partial append, keeps only window 1, and answers short read (eof = false).
    let w1: Vec<u8> = (0..READ_WINDOW)
        .map(|i| (i.wrapping_mul(17)) as u8)
        .collect();
    for (err_status, label) in [(Status::Io, "io"), (Status::Stale, "stale")] {
        let mut out = Writer::new();
        out.u32(0xfeed_face);
        let mut calls = Vec::new();
        read_into_xdr(0, TRANSFER_WINDOW, &mut out, |at, want, buf| {
            calls.push((at, want));
            if calls.len() == 1 {
                buf.extend_from_slice(&w1);
                Ok(false)
            } else {
                buf.extend_from_slice(b"partial-second-window-garbage");
                Err(err_status)
            }
        });
        assert_eq!(
            calls,
            vec![
                (0, READ_WINDOW as u32),
                (READ_WINDOW as u64, READ_WINDOW as u32)
            ],
            "{label}"
        );
        let bytes = out.into_bytes();
        assert_eq!(bytes.len(), 4 + 20 + w1.len() + pad(w1.len()), "{label}");
        let mut r = Reader::new(&bytes);
        assert_eq!(r.u32(), Ok(0xfeed_face));
        assert_eq!(r.u32(), Ok(0), "{label}: NFS3_OK");
        assert_eq!(r.bool(), Ok(false), "{label}: post_op_attr=false");
        assert_eq!(r.u32(), Ok(w1.len() as u32), "{label}: count");
        assert_eq!(r.bool(), Ok(false), "{label}: eof=false");
        assert_eq!(r.opaque(w1.len()), Ok(w1.as_slice()), "{label}: payload");
        assert_eq!(r.remaining(), 0, "{label}: no trailing partial bytes");
    }

    // 3. First window returns non-EOF near u64::MAX so the second window's
    //    `offset.checked_add(filled_so_far)` overflows u64 -> stops cleanly with
    //    eof=false and NEVER calls `read_window` a second time with a wrapped offset.
    let near_max = u64::MAX - READ_WINDOW as u64 + 1;
    let mut out = Writer::new();
    out.u32(0xabcd_ef01);
    let mut calls = Vec::new();
    read_into_xdr(near_max, TRANSFER_WINDOW, &mut out, |at, want, buf| {
        calls.push((at, want));
        assert_eq!(
            calls.len(),
            1,
            "second window must not be called after u64 overflow"
        );
        buf.extend_from_slice(&w1);
        Ok(false)
    });
    assert_eq!(calls, vec![(near_max, READ_WINDOW as u32)]);
    let bytes = out.into_bytes();
    assert_eq!(bytes.len(), 4 + 20 + w1.len() + pad(w1.len()));
    let mut r = Reader::new(&bytes);
    assert_eq!(r.u32(), Ok(0xabcd_ef01));
    assert_eq!(r.u32(), Ok(0));
    assert_eq!(r.bool(), Ok(false));
    assert_eq!(r.u32(), Ok(w1.len() as u32));
    assert_eq!(r.bool(), Ok(false));
    assert_eq!(r.opaque(w1.len()), Ok(w1.as_slice()));
    assert_eq!(r.remaining(), 0);
}
