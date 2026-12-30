//! Same-export Commit through the native client and the public call table.
use super::*;

#[path = "windows_outcomes.rs"]
mod outcomes;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt;

impl Offered {
    pub(super) fn writers(&self, names: &[&str]) -> SdkValue {
        with_field(
            self.receipt.clone(),
            "flush_files",
            SdkValue::List(names.iter().map(|s| SdkValue::text(*s)).collect()),
        )
    }

    pub(super) fn online<P>(
        &mut self,
        daemon: &Daemon<P>,
        names: &[&str],
        message: &str,
    ) -> String {
        let answer = daemon.run(
            &self.writers(names),
            &["commit", &self.ws, "--message", message],
            None,
        );
        assert_eq!(answer.get_text("outcome"), Some("committed"));
        assert_eq!(answer.get_text("message"), Some(message));
        let head = answer.get_text("commit").unwrap().to_owned();
        assert_ne!(head, self.head);
        self.head.clone_from(&head);
        self.status(daemon);
        head
    }

    fn wire_only(&self, daemon: &Daemon, absent: &str) {
        // No Windows redirector has opened this independent read-only offer.
        // The synchronous wire client below is its only client.
        {
            let mut wire = client::Client::connect((self.host, self.port).into(), ANON, ANON);
            let root = wire.mnt(&format!("/{}", self.share));
            assert_eq!(wire.lookup(&root, absent.as_bytes()).err(), Some(2));
        }
        let closed = daemon.run(
            &self.receipt,
            &["unmount", &self.ws, "--confirm-unc-closed"],
            None,
        );
        assert_eq!(closed.get_text("outcome"), Some("export_closed"));
        assert_eq!(closed.get("unmounted"), Some(&SdkValue::Bool(false)));
        self.end(daemon);
    }
}

#[test]
#[ignore = "needs Windows Client for NFS, four free loopback slots, isolated test Store and matching CLI/service"]
fn two_commits_one_unc() {
    let (store, temp, mut first) = session("online");
    let mut view = Offered::open(&first, 176, true);
    let write = "live-proof.bin";
    let path = view.root.join(write);
    let data: Vec<u8> = (0..70_169).map(|i| (i % 233) as u8).collect();
    let receipt = view.writers(&[write]);
    let run = |source: &SdkValue, why: &str| {
        first.run(source, &["commit", &view.ws], Some(why));
    };

    // No grant, no flush, and no automatic transition to a detached Commit.
    run(&receipt, "Busy");
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    writer.write_all(&data).unwrap();
    run(&receipt, "Busy");
    drop(writer); // no application sync_all
    run(&view.receipt, "Busy");
    let stale = with_field(
        receipt.clone(),
        "mount",
        SdkValue::text(u64::MAX.to_string()),
    );
    run(&stale, "InvalidInput");
    run(&view.writers(&[]), "InvalidInput");
    run(&view.writers(&["../wrong"]), "InvalidInput");
    run(&view.writers(&["NUL"]), "InvalidInput");
    run(&view.writers(&[write, "LIVE-PROOF.bin"]), "InvalidInput");
    run(&view.writers(&[write, "missing"]), "Failed");
    first.run(&view.receipt, &["unmount", &view.ws], Some("Dirty"));
    view.status(&first);
    view.check(write, Some(&data));
    let mut wire = client::Client::connect((view.host, view.port).into(), ANON, ANON);
    let root = wire.mnt(&format!("/{}", view.share));
    let file = wire.lookup(&root, write.as_bytes()).unwrap().0;
    wire.commit(&file).unwrap();
    let before = Offered::open(&first, 177, false);
    assert_eq!(before.head, view.head);
    before.wire_only(&first, write);
    println!("CHECK preparation refusals and NFS COMMIT left the Branch unchanged");

    let mut reader = fs::File::open(&path).unwrap();
    let one = view.online(&first, &[write], "first online");
    assert_eq!(wire.lookup(&root, write.as_bytes()).unwrap().0, file);
    let mut seen = Vec::new();
    reader.read_to_end(&mut seen).unwrap();
    assert!(seen == data);
    drop(reader);
    assert_eq!(fs::metadata(&path).unwrap().len(), data.len() as u64);
    assert!(fs::read_dir(&view.root)
        .unwrap()
        .any(|e| e.unwrap().file_name() == write));
    let snapshot = Offered::open(&first, 178, false);
    assert_eq!(snapshot.head, one);
    snapshot.check(write, Some(&data));
    first.run(
        &snapshot.writers(&[write]),
        &["commit", &snapshot.ws],
        Some("InvalidInput"),
    );
    println!("CHECK first live Commit verified by independent Windows reader");

    let mut changed = data[..16381].to_vec();
    changed.extend_from_slice(b"the next append");
    let mut writer = fs::OpenOptions::new().write(true).open(&path).unwrap();
    writer.set_len(16381).unwrap();
    writer.seek(SeekFrom::End(0)).unwrap();
    writer.write_all(b"the next append").unwrap();
    drop(writer);
    fs::create_dir(view.root.join("sub")).unwrap();
    fs::write(view.root.join("sub/later.txt"), b"second file").unwrap();
    let names = [write, "sub/later.txt"];
    let two = view.online(&first, &names, "second online");
    assert_ne!(one, two);
    assert_eq!(wire.lookup(&root, write.as_bytes()).unwrap().0, file);
    assert!(wire.read_all(&file, 8192) == changed);
    drop(wire);
    view.check(write, Some(&changed));
    assert_eq!(fs::metadata(&path).unwrap().len(), changed.len() as u64);
    assert_eq!(
        fs::read(view.root.join("sub/later.txt")).unwrap(),
        b"second file"
    );
    snapshot.check(write, Some(&data));
    snapshot.check("sub", None);
    let answer = first.run(&view.writers(&names), &["commit", &view.ws], None);
    assert_eq!(answer.get_text("outcome"), Some("unchanged"));
    assert_eq!(answer.get_text("commit"), Some(two.as_str()));
    view.status(&first);
    first.run(&view.receipt, &["unmount", &view.ws], Some("Busy"));
    view.check(write, Some(&changed));
    println!("CHECK same export two different Commits then unchanged, old reader isolated");

    std::thread::scope(|threads| {
        let a = threads.spawn(|| view.drain(&first, write));
        snapshot.drain(&first, write);
        a.join().unwrap();
    });
    snapshot.end(&first);
    first.run(
        &view.writers(&names),
        &["commit", &view.ws],
        Some("InvalidInput"),
    );
    view.end(&first);
    let trace = fs::read_to_string(first.home.join("home/trace/calls.jsonl")).unwrap();
    assert!(!trace.contains(write) && !trace.contains("later.txt"));
    let pid = first.process.0.id();
    first.process.terminate();
    let mut next = start(&temp, "restart", &store);
    assert_ne!(next.process.0.id(), pid);
    let read = Offered::open(&next, 179, false);
    assert_eq!(read.head, two);
    read.check(write, Some(&changed));
    assert_eq!(
        fs::read(read.root.join("sub/later.txt")).unwrap(),
        b"second file"
    );
    read.drain(&next, write);
    read.end(&next);
    next.process.terminate();
    println!("CHECK both files and second live head after service restart");
}

#[test]
#[ignore = "needs Windows Client for NFS, four free loopback slots, isolated test Store and matching CLI/service"]
fn peer_io_during_drain() {
    let (store, temp, mut first) = session("during");
    let head = peer_changes(
        &first,
        Offered::open(&first, 180, true),
        Offered::open(&first, 181, true),
        || Offered::open(&first, 182, false),
    );
    first.process.terminate();
    let mut next = start(&temp, "restart", &store);
    read_peers(&next, Offered::open(&next, 183, false), &head);
    next.process.terminate();
    println!("CHECK independent changes and merged head after service restart");
}

#[test]
#[ignore = "public CLI, private NTFS, same Windows SDK owner and four discovery slots"]
fn public_peer_io_during_drain() {
    use super::super::local::{new_root, provision};
    assert_eq!(
        std::env::var("LAYERFS_TEST_WINDOWS_UNC").as_deref(),
        Ok("default-ids")
    );
    let (root, head) = provision(&new_root());
    let temp = directory();
    let (mut service, driver) = Daemon::local(&root, temp.join("first"), 180).separate();
    let left = Offered::with_controller(&driver, 180, true, driver.config.clone());
    assert_eq!(left.head, head);
    let right = Offered::with_controller(
        &driver,
        181,
        true,
        service.controller(address(181)).unwrap(),
    );
    let rows = super::local_live::mounts(&root, &[&left, &right]);
    assert_ne!(rows[0], rows[1]);
    let merged = peer_changes(&driver, left, right, || {
        Offered::with_controller(
            &driver,
            182,
            false,
            service.controller(address(182)).unwrap(),
        )
    });
    super::local_live::mounts(&root, &[]);
    service.finish().unwrap();
    let mut next = Daemon::local(&root, temp.join("restart"), 183);
    assert_ne!(
        driver.config.get_text("instance"),
        next.config.get_text("instance")
    );
    read_peers(
        &next,
        Offered::with_controller(&next, 183, false, next.config.clone()),
        &merged,
    );
    next.process.finish().unwrap();
    super::local_live::mounts(&root, &[]);
    println!("CHECK two distinct GC mount rows and zero after release");
    println!("CHECK public SDK peer writes, merged head and two confirmed service exits");
}

fn read_peers<P>(next: &Daemon<P>, read: Offered, head: &str) {
    assert_eq!(read.head, head);
    read.check("left.bin", Some(b"one"));
    read.check("right.bin", Some(b"two"));
    read.check("during.bin", Some(b"while first prepares"));
    read.drain(next, "during.bin");
    read.end(next);
}

fn peer_changes<P: Sync>(
    first: &Daemon<P>,
    left: Offered,
    mut right: Offered,
    fresh: impl FnOnce() -> Offered,
) -> String {
    use std::sync::mpsc;
    use std::time::Duration;

    assert_ne!(left.ws, right.ws);
    assert_ne!(left.host, right.host);
    assert_ne!(
        left.receipt.get_int("namespace"),
        right.receipt.get_int("namespace")
    );
    assert_eq!(left.head, right.head);
    left.write("left.bin", b"one");
    right.write("right.bin", b"two");
    left.check("right.bin", None);
    right.check("left.bin", None);

    // The witness is closed at the second sample. Require peer I/O and
    // another observation of the original count before the later UMNT.
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let a = &left;
        let daemon = first;
        let waiting = scope.spawn(move || {
            let mut samples = 0;
            fixture::wait_for_late_umnt("CLI peer drain", &a.root.join("left.bin"), || {
                let count = a.status(daemon);
                samples += 1;
                if samples == 2 {
                    tx.send(count).unwrap();
                }
                count
            });
        });
        let before = rx.recv_timeout(Duration::from_secs(8)).unwrap();
        right.write("during.bin", b"while first prepares");
        right.check("during.bin", Some(b"while first prepares"));
        assert_eq!(left.status(first), before);
        assert!(!waiting.is_finished());
        println!("CHECK peer wrote and read while first waited for later UMNT");
        waiting.join().unwrap();
        assert!(left.status(first) > before);
    });
    left.close_verified_export(first);
    let a = left.publish(first);
    left.end(first);
    right.status(first);
    right.check("left.bin", None);
    right.check("right.bin", Some(b"two"));
    let fresh = fresh();
    assert_eq!(fresh.head, a);
    fresh.check("left.bin", Some(b"one"));
    fresh.check("right.bin", None);
    fresh.check("during.bin", None);
    println!("CHECK fresh reader sees first Commit, live peer keeps old base");

    let names = ["right.bin", "during.bin"];
    let answer = first.install(&right.writers(&names), &["commit", &right.ws], None);
    assert_eq!(answer.get_text("outcome"), Some("committed"));
    assert!(answer.get_bool("merged"));
    assert_eq!(answer.get_text("parent"), Some(a.as_str()));
    right.head = answer.get_text("commit").unwrap().to_owned();
    assert_ne!(right.head, a);
    right.status(first);
    println!("CHECK peer Commit merged and installed");
    let mut wire = client::Client::connect((right.host, right.port).into(), ANON, ANON);
    let root = wire.mnt(&format!("/{}", right.share));
    let file = wire.lookup(&root, b"left.bin").unwrap().0;
    assert_eq!(wire.read_all(&file, 8192), b"one");
    println!("CHECK left present in merged server view");
    let installed = fs::read(right.root.join("left.bin"));
    println!(
        "CHECK Windows merged open {:?}",
        installed
            .as_ref()
            .map(Vec::len)
            .map_err(|e| e.raw_os_error())
    );
    let listing = fs::read_dir(&right.root)
        .unwrap()
        .map(|r| r.unwrap().file_name())
        .collect::<Vec<_>>();
    let listed = listing.iter().any(|name| name == "left.bin");
    println!(
        "CHECK Windows merged list has left = {listed}, {} entries",
        listing.len()
    );
    assert_eq!(installed.unwrap(), b"one");
    assert!(listed);
    drop(wire);
    right.check("during.bin", Some(b"while first prepares"));
    fresh.check("during.bin", None);
    println!("CHECK active peer merged first publication into the same mount");
    std::thread::scope(|scope| {
        let peer = scope.spawn(|| right.drain(first, "during.bin"));
        fresh.drain(first, "left.bin");
        peer.join().unwrap();
    });
    right.end(first);
    fresh.end(first);
    right.head
}

// Diagnostic. Early failures must not strand other active client sessions.
#[test]
#[ignore = "needs Windows Client for NFS, two isolated slots and isolated test Store"]
fn client_after_merged_install() {
    let (_store, _temp, mut first) = session("visibility");
    let mut a = Offered::open(&first, 184, true);
    let mut b = Offered::open(&first, 185, true);
    a.write("from-a.bin", b"peer");
    a.write("other-a.bin", b"other");
    b.write("mine.bin", b"mine");
    b.check("from-a.bin", None);
    b.check("other-a.bin", None);
    a.online(&first, &["from-a.bin", "other-a.bin"], "left");
    b.check("from-a.bin", None);
    b.check("other-a.bin", None);
    let answer = first.install(
        &b.writers(&["mine.bin"]),
        &["commit", &b.ws, "--message", "merged"],
        None,
    );
    assert_eq!(answer.get_text("outcome"), Some("committed"));
    assert_eq!(answer.get_text("message"), Some("merged"));
    assert!(answer.get_bool("merged"));
    let new_head = answer.get_text("commit").unwrap().to_owned();
    assert_ne!(b.head, new_head);
    b.head = new_head;
    b.status(&first);
    let mut wire = client::Client::connect((b.host, b.port).into(), ANON, ANON);
    let root = wire.mnt(&format!("/{}", b.share));
    let file = wire.lookup(&root, b"from-a.bin").unwrap().0;
    assert_eq!(wire.read_all(&file, 8192), b"peer");
    println!("CHECK merged server file visible");
    drop(wire);
    let installed = fs::read(b.root.join("from-a.bin"));
    println!(
        "CHECK first Windows open {:?}",
        installed
            .as_ref()
            .map(Vec::len)
            .map_err(|e| e.raw_os_error())
    );
    let other = fs::metadata(b.root.join("other-a.bin"));
    println!(
        "CHECK Windows other {:?}",
        other
            .as_ref()
            .map(|m| m.len())
            .map_err(|e| e.raw_os_error())
    );
    let listing = fs::read_dir(&b.root)
        .unwrap()
        .map(|r| r.unwrap().file_name())
        .collect::<Vec<_>>();
    let listed = listing.iter().any(|name| name == "from-a.bin");
    println!(
        "CHECK Windows list has left = {listed}, {} entries",
        listing.len()
    );
    std::thread::scope(|scope| {
        let peer = scope.spawn(|| b.drain(&first, "mine.bin"));
        a.drain(&first, "from-a.bin");
        peer.join().unwrap();
    });
    a.end(&first);
    b.end(&first);
    first.process.terminate();
    assert_eq!(installed.unwrap(), b"peer");
    assert!(listed);
    assert_eq!(other.unwrap().len(), 5);
    println!("CHECK first client query after merged install saw both");
}

#[test]
#[ignore = "needs Windows Client for NFS, two isolated slots and isolated test Store"]
fn merged_nested_directory_and_attributes() {
    let (_store, _temp, mut first) = session("nested");
    let mut a = Offered::open(&first, 186, true);
    let dir = "level/bucket";
    fs::create_dir(a.root.join("level")).unwrap();
    fs::create_dir(a.root.join(dir)).unwrap();
    let old = "level/bucket/old.bin";
    let gone = "level/bucket/gone.bin";
    let added = "level/bucket/zz-new.bin";
    a.write(old, b"before");
    a.write(gone, b"removed");

    // Seed a multi-page directory via a separate synchronous NFS client.
    // Only the two Windows-written files require redirector preparation.
    const PADDING: usize = 311;
    {
        let mut wire = client::Client::connect((a.host, a.port).into(), ANON, ANON);
        let root = wire.mnt(&format!("/{}", a.share));
        let level = wire.lookup(&root, b"level").unwrap().0;
        let bucket = wire.lookup(&level, b"bucket").unwrap().0;
        for i in 0..PADDING {
            let name = format!("entry-in-the-first-listing-{i:03}");
            let how = client::How::Guarded(client::Set {
                mode: Some(0o666),
                ..Default::default()
            });
            wire.create(&bucket, name.as_bytes(), how).unwrap();
        }
    }
    let base = a.online(&first, &[old, gone], "directory base");
    let mut b = Offered::open(&first, 187, true);
    assert_eq!(b.head, base);
    b.write("mine.bin", b"mine");
    let listed = || {
        fs::read_dir(b.root.join(dir))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let mut expected = listed();
    assert_eq!(expected.len(), PADDING + 2);
    assert_eq!(fs::read(b.root.join(old)).unwrap(), b"before");
    assert_eq!(fs::read(b.root.join(gone)).unwrap(), b"removed");
    assert_eq!(
        fs::metadata(b.root.join(added)).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    println!("CHECK three nested names cached in a multi-page directory");
    fs::write(a.root.join(old), b"replacement data").unwrap();
    fs::remove_file(a.root.join(gone)).unwrap();
    a.write(added, b"after");
    let second = a.online(&first, &[old, added], "directory changes");
    assert_eq!(fs::read(b.root.join(old)).unwrap(), b"before");
    assert_eq!(
        fs::metadata(b.root.join(added)).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );

    let before = b.status(&first);
    let answer = first.install(&b.writers(&["mine.bin"]), &["commit", &b.ws], None);
    assert_eq!(answer.get_text("outcome"), Some("committed"));
    assert!(answer.get_bool("merged"));
    assert_eq!(answer.get_text("parent"), Some(second.as_str()));
    b.head = answer.get_text("commit").unwrap().to_owned();
    // No enumeration, wire query or repeated open before the direct reads.
    let new = fs::read(b.root.join(added));
    let length = fs::metadata(b.root.join(old)).map(|m| m.len());
    let bytes = fs::read(b.root.join(old));
    let removed = fs::metadata(b.root.join(gone)).err().map(|e| e.kind());
    let after = listed();
    assert!(b.status(&first) > before);
    println!("CHECK post-install client idle on the same export");
    println!(
        "CHECK Windows listed addition={} removal={}",
        after.contains(std::ffi::OsStr::new("zz-new.bin")),
        !after.contains(std::ffi::OsStr::new("gone.bin"))
    );
    {
        let mut wire = client::Client::connect((b.host, b.port).into(), ANON, ANON);
        let root = wire.mnt(&format!("/{}", b.share));
        let level = wire.lookup(&root, b"level").unwrap().0;
        let bucket = wire.lookup(&level, b"bucket").unwrap().0;
        let (replacement, attr) = wire.lookup(&bucket, b"old.bin").unwrap();
        let (added, _) = wire.lookup(&bucket, b"zz-new.bin").unwrap();
        assert_eq!(attr.size, 16);
        assert_eq!(wire.read_all(&replacement, 8192), b"replacement data");
        assert_eq!(wire.read_all(&added, 8192), b"after");
        assert_eq!(wire.lookup(&bucket, b"gone.bin").err(), Some(2));
        println!("CHECK server nested addition removal update correct");
    }
    println!(
        "CHECK merged nested new={:?} size={length:?} old={:?} removed={removed:?} entries={}",
        new.as_ref().map(Vec::len),
        bytes.as_ref().map(Vec::len),
        after.len()
    );
    std::thread::scope(|scope| {
        let peer = scope.spawn(|| b.drain(&first, "mine.bin"));
        a.drain(&first, old);
        peer.join().unwrap();
    });
    a.end(&first);
    b.end(&first);
    first.process.terminate();
    assert_eq!(new.unwrap(), b"after");
    assert_eq!(length.unwrap(), 16);
    assert_eq!(bytes.unwrap(), b"replacement data");
    assert_eq!(removed, Some(std::io::ErrorKind::NotFound));
    assert!(expected.remove(std::ffi::OsStr::new("gone.bin")));
    assert!(expected.insert("zz-new.bin".into()));
    assert_eq!(after, expected);
    println!("CHECK changed nested file, new and removed names and complete merged listing");
}
