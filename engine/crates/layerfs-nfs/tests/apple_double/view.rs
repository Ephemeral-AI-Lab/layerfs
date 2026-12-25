//! A `._` name the Workspace view holds is an ordinary Workspace file while
//! the export keeps macOS AppleDouble companions out: READDIR lists it and
//! LOOKUP, READ, WRITE, CREATE, RENAME onto it and REMOVE reach it; only a
//! `._` name the view does not hold is a companion in export memory.
use crate::client;
use crate::rig;
use crate::spy;
use client::{Client, How, Set, ACCES, EXIST, NOENT, NOTDIR};
use std::{fs, net::TcpListener, path::PathBuf, sync::atomic::Ordering, sync::Arc, time::Duration};

const UID: u32 = 501;
const GID: u32 = 20;
/// The first serial of the export's own companions.
const COMPANIONS: u64 = 1 << 62;

fn temp(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("layerfs-nfs-adv{}-{label}", std::process::id()))
}

#[test]
fn a_base_dot_underscore_file_is_listed_read_and_written_like_any_other() {
    let base = temp("view");
    let tree = base.join("tree");
    drop(fs::remove_dir_all(&base));
    fs::create_dir_all(tree.join("d")).unwrap();
    fs::write(tree.join("foo"), b"main\n").unwrap();
    fs::write(tree.join("._foo"), b"committed AppleDouble\n").unwrap();
    fs::write(tree.join("d/._bar"), b"nested\n").unwrap();
    fs::write(tree.join("plain.txt"), b"plain\n").unwrap();
    fs::write(tree.join("other"), b"replacement\n").unwrap();
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");

    // READDIR and LOOKUP agree: the listed name opens, from the Workspace.
    let (entries, _) = c.list(&root, 64 * 1024, true);
    assert!(entries.iter().any(|entry| entry.name == b"._foo"));
    let (real, attr) = c.lookup(&root, b"._foo").unwrap();
    assert!(
        attr.fileid < COMPANIONS,
        "a Workspace inode, not a companion"
    );
    assert_eq!(attr.size, 22);
    assert_eq!(c.read_all(&real, 4096), b"committed AppleDouble\n");
    let (d, _) = c.lookup(&root, b"d").unwrap();
    let (nested, _) = c.lookup(&d, b"._bar").unwrap();
    assert_eq!(c.read_all(&nested, 4096), b"nested\n");

    // CREATE of a name the view holds is the ordinary CREATE of that file:
    // GUARDED finds it taken, UNCHECKED opens it, and no companion shadows it.
    let guarded = c.create(&root, b"._foo", How::Guarded(Set::default()));
    assert_eq!(guarded.map(|_| ()), Err(EXIST));
    let opened = c
        .create(&root, b"._foo", How::Unchecked(Set::default()))
        .unwrap();
    assert_eq!(
        (opened.handle.clone(), opened.attr.size),
        (real.clone(), 22)
    );
    assert_eq!(server.held().companions, 0);

    // WRITE reaches the Workspace file.
    c.write(&real, 0, b"COMMITTED").unwrap();
    assert_eq!(c.read_all(&real, 4096), b"COMMITTED AppleDouble\n");

    // A new companion of a file with no real `._` name behaves as before:
    // export memory, never listed, never committed.
    let companion = c.touch(&root, b"._plain.txt", 0o644).unwrap();
    assert!(companion.attr.fileid >= COMPANIONS);
    c.write(&companion.handle, 0, b"xattr").unwrap();
    let (found, _) = c.lookup(&root, b"._plain.txt").unwrap();
    assert_eq!(found, companion.handle);
    assert_eq!(server.held().companions, 1);
    let (entries, _) = c.list(&root, 64 * 1024, true);
    assert!(!entries.iter().any(|entry| entry.name == b"._plain.txt"));
    // A new `._` name is still kept out of the Workspace: a file is not
    // renamed onto one the view lacks, but replaces one the view holds.
    let refused = c.rename(&root, b"plain.txt", &root, b"._new").map(|_| ());
    assert_eq!(refused, Err(ACCES));
    c.rename(&root, b"other", &d, b"._bar").unwrap();
    let (replaced, _) = c.lookup(&d, b"._bar").unwrap();
    assert_eq!(c.read_all(&replaced, 4096), b"replacement\n");
    // REMOVE of a name the view holds removes the Workspace file.
    c.remove(&d, b"._bar").unwrap();
    assert_eq!(c.lookup(&d, b"._bar").map(|_| ()), Err(NOENT));

    // The Commit holds the edited `._foo` and the removal, not the companion.
    server.close_files().unwrap();
    let done = rig.commit();
    assert!(done.history.is_some(), "{:?}", done.history);
    let view = rig.view([79; 32]);
    let viewer = rig.serve_view(TcpListener::bind("127.0.0.1:0").unwrap(), &view, UID, GID);
    let mut v = Client::connect(viewer.local_addr(), UID, GID);
    let view_root = v.mnt("/");
    let (handle, _) = v.lookup(&view_root, b"._foo").unwrap();
    assert_eq!(v.read_all(&handle, 4096), b"COMMITTED AppleDouble\n");
    assert_eq!(v.lookup(&view_root, b"._plain.txt").map(|_| ()), Err(NOENT));
    let (view_d, _) = v.lookup(&view_root, b"d").unwrap();
    assert_eq!(v.lookup(&view_d, b"._bar").map(|_| ()), Err(NOENT));
    drop(v);
    let _released = viewer.stop();
    rig.close_view(view);
    drop(c);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    drop(fs::remove_dir_all(&base));
}

#[test]
fn mkdir_clean_dirs_skips_view_lookup_until_installed() {
    let base = temp("mkdir-clean-dirs");
    let tree = base.join("tree");
    drop(fs::remove_dir_all(&base));
    fs::create_dir_all(&tree).unwrap();
    fs::write(tree.join("seed"), b"seed\n").unwrap();
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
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
    let mut c = Client::connect(server.local_addr(), UID, GID);
    c.wire = Some(watch.wire.clone());
    let root = c.mnt("/");

    // Create a fresh directory via MKDIR and confirm AppleDouble ._ lookups,
    // creates, and removes skip engine view_holds / lookup_view visits.
    let fresh = c.mkdir(&root, b"fresh", 0o755).unwrap();
    let visits_before = watch.visits.load(Ordering::Acquire);
    assert_eq!(c.lookup(&fresh.handle, b"._absent").map(|_| ()), Err(NOENT));
    let comp = c.touch(&fresh.handle, b"._comp", 0o644).unwrap();
    assert!(comp.attr.fileid >= COMPANIONS);
    let (looked, _) = c.lookup(&fresh.handle, b"._comp").unwrap();
    assert_eq!(looked, comp.handle);
    c.remove(&fresh.handle, b"._comp").unwrap();
    assert_eq!(
        watch.visits.load(Ordering::Acquire),
        visits_before,
        "MKDIR directory must skip engine view lookups for ._* names"
    );

    // RMDIR removes the directory from clean_apple_double_dirs cleanly.
    let _doomed = c.mkdir(&root, b"doomed", 0o755).unwrap();
    c.rmdir(&root, b"doomed").unwrap();

    // After installed(), clean_apple_double_dirs is cleared so ._* checks the view again.
    server.installed().unwrap();
    let visits_before_install_check = watch.visits.load(Ordering::Acquire);
    assert_eq!(
        c.lookup(&fresh.handle, b"._after_install").map(|_| ()),
        Err(NOENT)
    );
    assert_eq!(
        watch.visits.load(Ordering::Acquire),
        visits_before_install_check + 1,
        "installed() must clear clean_apple_double_dirs so ._ lookups check the view again"
    );

    drop(c);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    drop(fs::remove_dir_all(&base));
}

#[test]
fn symlink_is_not_a_directory_for_apple_double_lookup() {
    let base = temp("symlink-parent");
    let tree = base.join("tree");
    drop(fs::remove_dir_all(&base));
    fs::create_dir_all(&tree).unwrap();
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");
    let link = c.symlink(&root, b"link", b"target").unwrap();
    let ordinary = c.lookup(&link.handle, b"absent").map(|_| ());
    let companion = c.lookup(&link.handle, b"._absent").map(|_| ());
    let file = c.touch(&root, b"file", 0o644).unwrap();
    let file_ordinary = c.lookup(&file.handle, b"absent").map(|_| ());
    let file_companion = c.lookup(&file.handle, b"._absent").map(|_| ());
    drop(c);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    drop(fs::remove_dir_all(&base));
    assert_eq!(outstanding, 0);
    assert_eq!(ordinary, Err(NOTDIR));
    assert_eq!(
        companion, ordinary,
        "symlink parent must return NOTDIR for ._ lookup, matching ordinary lookup"
    );
    assert_eq!(file_ordinary, Err(NOTDIR));
    assert_eq!(file_companion, file_ordinary);
}

#[test]
fn existing_enumerated_clean_dirs_skip_view_lookup_until_invalidated() {
    let base = temp("existing-clean-dirs");
    let tree = base.join("tree");
    drop(fs::remove_dir_all(&base));
    fs::create_dir_all(tree.join("clean_dir")).unwrap();
    fs::write(tree.join("clean_dir/alpha"), b"a\n").unwrap();
    fs::write(tree.join("clean_dir/beta"), b"b\n").unwrap();
    fs::create_dir_all(tree.join("paged_plus")).unwrap();
    fs::create_dir_all(tree.join("paged_plain")).unwrap();
    for i in 0..12 {
        let name = format!("file_{i:02}");
        fs::write(tree.join("paged_plus").join(&name), b"p\n").unwrap();
        fs::write(tree.join("paged_plain").join(&name), b"q\n").unwrap();
    }
    fs::create_dir_all(tree.join("dirty_dir")).unwrap();
    fs::write(tree.join("dirty_dir/foo"), b"foo\n").unwrap();
    fs::write(tree.join("dirty_dir/._foo"), b"real\n").unwrap();

    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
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
    let mut c = Client::connect(server.local_addr(), UID, GID);
    c.wire = Some(watch.wire.clone());
    let root = c.mnt("/");

    let (clean_dir, _) = c.lookup(&root, b"clean_dir").unwrap();
    let (paged_plus, _) = c.lookup(&root, b"paged_plus").unwrap();
    let (paged_plain, _) = c.lookup(&root, b"paged_plain").unwrap();
    let (dirty_dir, _) = c.lookup(&root, b"dirty_dir").unwrap();

    // Before enumeration, accessing ._* in an existing directory checks the view.
    let before = watch.visits.load(Ordering::Acquire);
    assert_eq!(c.lookup(&clean_dir, b"._alpha").map(|_| ()), Err(NOENT));
    assert_eq!(watch.visits.load(Ordering::Acquire), before + 1);

    // Partial enumeration (did not reach EOF) must NOT mark the directory clean.
    let (first_page, _verf, eof) = c.readdir(&paged_plus, 0, 0, 768, true).unwrap();
    assert!(!eof && !first_page.is_empty());
    let before = watch.visits.load(Ordering::Acquire);
    assert_eq!(c.lookup(&paged_plus, b"._file_00").map(|_| ()), Err(NOENT));
    assert_eq!(watch.visits.load(Ordering::Acquire), before + 1);

    // Full READDIRPLUS / READDIR to EOF (single-page and multi-page) without ._*
    // marks those existing directories clean, skipping view lookups afterwards.
    let (_, clean_calls) = c.list(&clean_dir, 64 * 1024, true);
    assert_eq!(clean_calls, 1);
    let (_, plus_calls) = c.list(&paged_plus, 768, true);
    assert!(plus_calls > 1);
    let (_, plain_calls) = c.list(&paged_plain, 512, false);
    assert!(plain_calls > 1);

    for dir in [&clean_dir, &paged_plus, &paged_plain] {
        let visits_before = watch.visits.load(Ordering::Acquire);
        assert_eq!(c.lookup(dir, b"._absent").map(|_| ()), Err(NOENT));
        let comp = c.touch(dir, b"._comp", 0o644).unwrap();
        assert!(comp.attr.fileid >= COMPANIONS);
        let (looked, _) = c.lookup(dir, b"._comp").unwrap();
        assert_eq!(looked, comp.handle);
        c.remove(dir, b"._comp").unwrap();
        assert_eq!(
            watch.visits.load(Ordering::Acquire),
            visits_before,
            "enumerated clean directory must skip engine view lookups for ._* names"
        );
    }

    // An existing directory that contains a real ._* entry must NOT be marked clean.
    let (_, _) = c.list(&dirty_dir, 64 * 1024, true);
    let (real, real_attr) = c.lookup(&dirty_dir, b"._foo").unwrap();
    assert!(real_attr.fileid < COMPANIONS);
    assert_eq!(c.read_all(&real, 4096), b"real\n");
    let before = watch.visits.load(Ordering::Acquire);
    assert_eq!(c.lookup(&dirty_dir, b"._absent").map(|_| ()), Err(NOENT));
    assert_eq!(watch.visits.load(Ordering::Acquire), before + 1);

    // After installed(), clean_apple_double_dirs is cleared so ._* checks the view again.
    server.installed().unwrap();
    for dir in [&clean_dir, &paged_plus, &paged_plain] {
        let before = watch.visits.load(Ordering::Acquire);
        assert_eq!(c.lookup(dir, b"._after_install").map(|_| ()), Err(NOENT));
        assert_eq!(
            watch.visits.load(Ordering::Acquire),
            before + 1,
            "installed() must invalidate enumerated clean directories"
        );
    }

    drop(c);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    drop(fs::remove_dir_all(&base));
}
