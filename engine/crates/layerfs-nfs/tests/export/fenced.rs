//! A fenced export: once a call's ticket release panicked, every call is
//! answered without the kernel, in the failure shape RFC 1813 gives it.
use crate::{client, rig, spy};
use client::{Client, MOUNT, NFS};
use layerfs_daemon::Mounted;
use layerfs_nfs::protocol::{
    rpc::{write_record, Records},
    xdr::{Reader, Writer},
};
use std::{
    fs,
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

const UID: u32 = 501;
const GID: u32 = 20;
/// `msg_type` of a reply.
const REPLY: u32 = 1;
const ACCEPTED: u32 = 0;
const PROGRAM_UNAVAILABLE: u32 = 1;
const PROGRAM_MISMATCH: u32 = 2;
const PROCEDURE_UNAVAILABLE: u32 = 3;
const SYSTEM_ERR: u32 = 5;
/// `NFS3ERR_IO`.
const IO: u32 = 5;
/// `reject_stat` of a denied reply whose RPC version is not served.
const RPC_MISMATCH: u32 = 0;

/// One raw reply: whether it was denied, its accept or reject status, and
/// what follows that status.
#[derive(Debug, PartialEq, Eq)]
struct Answer {
    denied: bool,
    status: u32,
    rest: Vec<u8>,
}
/// One CALL record with AUTH_UNIX credentials, for the RPC versions,
/// programs and versions the protocol client cannot name.
fn call_record(rpcvers: u32, program: u32, version: u32, procedure: u32) -> Writer {
    let mut credential = Writer::new();
    credential.u32(0).opaque(b"test").u32(UID).u32(GID).u32(0);
    let mut call = Writer::new();
    call.u32(0x215)
        .u32(0)
        .u32(rpcvers)
        .u32(program)
        .u32(version)
        .u32(procedure);
    call.u32(1).opaque(credential.as_bytes());
    call.u32(0).u32(0);
    call
}
fn raw(address: SocketAddr, rpcvers: u32, program: u32, version: u32, procedure: u32) -> Answer {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write_record(
        &mut stream,
        call_record(rpcvers, program, version, procedure).as_bytes(),
    )
    .unwrap();
    let record = Records::new().read(&mut stream).unwrap().unwrap();
    let mut reader = Reader::new(&record);
    assert_eq!(reader.u32().unwrap(), 0x215);
    assert_eq!(reader.u32().unwrap(), REPLY, "a reply");
    let denied = reader.u32().unwrap() == 1;
    if !denied {
        assert_eq!(reader.u32().unwrap(), 0, "an AUTH_NONE verifier");
        assert!(reader.opaque(400).unwrap().is_empty());
    }
    let status = reader.u32().unwrap();
    let rest = record[record.len() - reader.remaining()..].to_vec();
    Answer {
        denied,
        status,
        rest,
    }
}
fn words(values: &[u32]) -> Vec<u8> {
    let mut out = Writer::new();
    for value in values {
        out.u32(*value);
    }
    out.into_bytes()
}

#[test]
fn terminal_io_replies_decode_cleanly_for_every_rfc1813_and_mount_class() {
    let base = temp("every-class");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let watch = Arc::new(spy::Watch::default());
    let services = Arc::new(spy::Spy {
        inner: Arc::new(Mounted(rig.bound.clone())),
        watch: watch.clone(),
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = rig.export_services(listener, services, UID, GID, false);
    let address = server.local_addr();
    let mut c = Client::connect(address, UID, GID);
    c.wire = Some(watch.wire.clone());
    let root = c.mnt("/");
    assert!(c.getattr(&root).is_ok());
    let [nfs_mismatch, mount_mismatch, unknown_program, rpc_mismatch] = [
        raw(address, 2, NFS, 2, 1),
        raw(address, 2, MOUNT, 2, 1),
        raw(address, 2, 100_999, 3, 1),
        raw(address, 1, NFS, 3, 1),
    ];

    // The CREATE is answered; the release of its ticket then panics.
    watch.panic_reply_attempted.store(true, Ordering::Release);
    let before = *watch.wire.counts.lock().unwrap();
    assert!(c.touch(&root, b"answered", 0o644).is_ok());
    assert_eq!(
        *watch.wire.counts.lock().unwrap(),
        (before.0 + 1, before.1 + 1)
    );
    // The release runs on the connection's thread once the reply left.
    until("the export is fenced and retained request recorded", || {
        server.terminal() && watch.retained_notified.lock().unwrap().len() == 1
    });
    assert_eq!(
        *watch.retained_notified.lock().unwrap(),
        vec![(before.0 + 1, before.1 + 1)]
    );
    assert_eq!(server.panicked_calls(), 1);
    assert_eq!(server.held().panicked_calls, 1);
    assert!(server.commit_refused());
    // The ticket whose release panicked is kept, still owed.
    assert_eq!((server.retained_mutations(), server.owed_tickets()), (1, 1));

    // NFSv3: each procedure fails in its own result shape, with nothing
    // behind it.
    for (procedure, absent) in [
        (1, 0),
        (3, 1),
        (4, 1),
        (5, 1),
        (6, 1),
        (16, 1),
        (17, 1),
        (18, 1),
        (19, 1),
        (20, 1),
        (2, 2),
        (7, 2),
        (8, 2),
        (9, 2),
        (10, 2),
        (11, 2),
        (12, 2),
        (13, 2),
        (21, 2),
        (15, 3),
        (14, 4),
    ] {
        let mut arguments = Writer::new();
        arguments.opaque(&root);
        let (accept, rest) = c.call(NFS, procedure, arguments.as_bytes());
        assert_eq!(accept, ACCEPTED, "procedure {procedure}");
        let mut reader = Reader::new(&rest);
        assert_eq!(reader.u32().unwrap(), IO, "procedure {procedure}");
        for _ in 0..absent {
            assert!(!reader.bool().unwrap(), "procedure {procedure}");
        }
        assert_eq!(reader.remaining(), 0, "procedure {procedure}");
    }
    // NULL has no result to fail, and an unknown procedure is no NFS call.
    assert_eq!(c.call(NFS, 0, &[]), (SYSTEM_ERR, Vec::new()));
    assert_eq!(c.call(NFS, 22, &[]), (PROCEDURE_UNAVAILABLE, Vec::new()));
    // A fenced export is neither mounted nor listed.
    for procedure in 0..=5 {
        assert_eq!(c.call(MOUNT, procedure, &[]), (SYSTEM_ERR, Vec::new()));
    }
    assert_eq!(c.call(MOUNT, 6, &[]), (PROCEDURE_UNAVAILABLE, Vec::new()));
    // What the export never served is refused as it always was.
    assert_eq!(raw(address, 2, NFS, 2, 1), nfs_mismatch);
    assert_eq!(
        nfs_mismatch,
        Answer {
            denied: false,
            status: PROGRAM_MISMATCH,
            rest: words(&[3, 3]),
        }
    );
    assert_eq!(raw(address, 2, MOUNT, 2, 1), mount_mismatch);
    assert_eq!(raw(address, 2, 100_999, 3, 1), unknown_program);
    assert_eq!(
        unknown_program,
        Answer {
            denied: false,
            status: PROGRAM_UNAVAILABLE,
            rest: Vec::new(),
        }
    );
    assert_eq!(raw(address, 1, NFS, 3, 1), rpc_mismatch);
    assert_eq!(
        rpc_mismatch,
        Answer {
            denied: true,
            status: RPC_MISMATCH,
            rest: words(&[2, 2]),
        }
    );
    // A record that is no call still gets no reply and ends nothing.
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write_record(&mut stream, &[0; 4]).unwrap();
    write_record(&mut stream, call_record(2, NFS, 3, 0).as_bytes()).unwrap();
    let record = Records::new().read(&mut stream).unwrap().unwrap();
    let mut expected = Writer::new();
    expected
        .u32(0x215)
        .u32(REPLY)
        .u32(ACCEPTED)
        .u32(0)
        .u32(0)
        .u32(SYSTEM_ERR);
    assert_eq!(record, expected.as_bytes());

    drop(c);
    drop(stream);
    let released = server.shutdown();
    assert_eq!(released.panicked_calls, 1);
    assert!(server.joined());
    drop(server);
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

/// A panicking call whose mount is told through a hook that panics too: the
/// fence, the telling and the reply are contained one by one, so the client
/// still gets `NFS3ERR_IO` instead of the end of its connection, and every
/// ticket of the call is released or kept.
#[test]
fn panicking_retained_hook_still_fences_answers_io_and_keeps_tickets() {
    // Stage 1: the answer panics after the first window published, and
    // telling the mount of the panicked call panics too.
    let base = temp("hook-panic");
    drop(fs::remove_dir_all(&base));
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let watch = Arc::new(spy::Watch::default());
    let services = Arc::new(spy::Spy {
        inner: Arc::new(Mounted(rig.bound.clone())),
        watch: watch.clone(),
    });
    let server = rig.export_services(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        services,
        UID,
        GID,
        false,
    );
    let mut c = Client::connect(server.local_addr(), UID, GID);
    c.wire = Some(watch.wire.clone());
    let root = c.mnt("/");
    let (file, _) = c.walk_to(&root, "README.md").unwrap();
    watch.panic_request_retained.store(1, Ordering::Release);
    *watch.panic_write_at.lock().unwrap() = Some(layerfs_overlay::WRITE_WINDOW as u64);
    let payload = vec![7u8; 2 * layerfs_overlay::WRITE_WINDOW];
    assert_eq!(c.write(&file, 0, &payload).map(|_| 0u32), Err(IO));
    until("the export is fenced and its one ticket released", || {
        server.terminal() && watch.released_after.load(Ordering::Acquire) == 1
    });
    assert_eq!(server.panicked_calls(), 1);
    assert_eq!(watch.released_before.load(Ordering::Acquire), 0);
    assert_eq!((server.retained_mutations(), server.owed_tickets()), (0, 0));
    assert_eq!(c.getattr(&file).map(|_| 0u32), Err(IO));

    // Stage 2: the release of an answered call's ticket panics, and telling
    // the mount of the kept ticket panics too.
    drop(c);
    let released = server.shutdown();
    assert_eq!(released.panicked_calls, 1);
    drop(server);
    assert_eq!(rig.stop(released).1, 0);
    fs::remove_dir_all(base).unwrap();

    let base = temp("hook-panic-stage2");
    drop(fs::remove_dir_all(&base));
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let watch = Arc::new(spy::Watch::default());
    let services = Arc::new(spy::Spy {
        inner: Arc::new(Mounted(rig.bound.clone())),
        watch: watch.clone(),
    });
    let server = rig.export_services(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        services,
        UID,
        GID,
        false,
    );
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");
    watch.panic_reply_attempted.store(true, Ordering::Release);
    watch.panic_request_retained.store(1, Ordering::Release);
    assert!(c.touch(&root, b"stage2", 0o644).is_ok());
    until("the export is fenced with its ticket kept", || {
        server.terminal() && server.owed_tickets() == 1
    });
    assert_eq!(server.panicked_calls(), 1);
    assert_eq!(server.retained_mutations(), 1);
    assert_eq!(c.getattr(&root).map(|_| 0u32), Err(IO));
    drop(c);
    let released = server.shutdown();
    assert_eq!(released.panicked_calls, 1);
    drop(server);
    assert_eq!(rig.stop(released).1, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn broken_stderr_pipe_still_fences_replies_io_and_releases_tickets() {
    const CHILD_ENV: &str = "LAYERFS_NFS_BROKEN_STDERR_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        let mut ready = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut ready).unwrap();

        let base = temp("broken-stderr");
        drop(fs::remove_dir_all(&base));
        let tree = base.join("tree");
        source(&tree);
        let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
        let watch = Arc::new(spy::Watch::default());
        let services = Arc::new(spy::Spy {
            inner: Arc::new(Mounted(rig.bound.clone())),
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
        let mut c = Client::connect(address, UID, GID);
        let root = c.mnt("/");
        let (file, _) = c.walk_to(&root, "README.md").unwrap();

        // Trigger Stage 1 panic (answer panics after publishing window 1):
        // broken stderr must not block NFS3ERR_IO reply or ticket release.
        *watch.panic_write_at.lock().unwrap() = Some(layerfs_overlay::WRITE_WINDOW as u64);
        let payload = vec![7u8; 2 * layerfs_overlay::WRITE_WINDOW];
        assert_eq!(c.write(&file, 0, &payload).map(|_| 0u32), Err(IO));
        until("broken-stderr export fenced and ticket released", || {
            server.terminal() && watch.released_after.load(Ordering::Acquire) == 1
        });
        assert_eq!(c.getattr(&file).map(|_| 0u32), Err(IO));

        // Second clean export exercises Stage 2 panic (Tickets::replied panics)
        // with broken stderr.
        drop(c);
        let released = server.shutdown();
        assert_eq!(released.panicked_calls, 1);
        drop(server);
        assert_eq!(rig.stop(released).1, 0);
        fs::remove_dir_all(base).unwrap();

        let base2 = temp("broken-stderr-stage2");
        drop(fs::remove_dir_all(&base2));
        let tree2 = base2.join("tree");
        source(&tree2);
        let rig2 = rig::Rig::new(&tree2, &base2.join("rig"), Duration::from_secs(30));
        let watch2 = Arc::new(spy::Watch::default());
        let services2 = Arc::new(spy::Spy {
            inner: Arc::new(Mounted(rig2.bound.clone())),
            watch: watch2.clone(),
        });
        let server2 = rig2.export_services(
            TcpListener::bind("127.0.0.1:0").unwrap(),
            services2,
            UID,
            GID,
            false,
        );
        let mut c2 = Client::connect(server2.local_addr(), UID, GID);
        let root2 = c2.mnt("/");
        watch2.panic_reply_attempted.store(true, Ordering::Release);
        assert!(c2.touch(&root2, b"stage2", 0o644).is_ok());
        until("stage 2 broken-stderr export fenced", || {
            server2.terminal() && watch2.retained_notified.lock().unwrap().len() == 1
        });
        assert_eq!(c2.getattr(&root2).map(|_| 0u32), Err(IO));
        drop(c2);
        let released2 = server2.shutdown();
        assert_eq!(released2.panicked_calls, 1);
        drop(server2);
        assert_eq!(rig2.stop(released2).1, 0);
        fs::remove_dir_all(base2).unwrap();
        return;
    }

    let exe = std::env::current_exe().unwrap();
    let mut child = std::process::Command::new(exe)
        .args([
            "fenced::broken_stderr_pipe_still_fences_replies_io_and_releases_tickets",
            "--exact",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Close stderr read end before signaling the child to trigger fence().
    drop(child.stderr.take());
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "child failed with broken stderr: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout)
    );
}

/// Waits for `condition` to hold, for five seconds at most.
fn until(what: &str, mut condition: impl FnMut() -> bool) {
    let settled = std::time::Instant::now() + Duration::from_secs(5);
    while !condition() && std::time::Instant::now() < settled {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(condition(), "{what}");
}
fn temp(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("layerfs-nfs-f{}-{label}", std::process::id()))
}
fn source(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("README.md"), b"# fixture\nhello nfs\n").unwrap();
    fs::write(root.join("src/lib.rs"), b"pub fn answer() -> u32 { 42 }\n").unwrap();
}
