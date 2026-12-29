//! A committed Branch served read-only over loopback NFSv3: every path,
//! byte, link target, mode and identity of the source tree through the
//! protocol alone, the synthetic kernel's reference discipline, cookies,
//! refusals and stale handles across engine mounts.
use crate::client;
use crate::rig;
use crate::spy;
#[allow(dead_code)]
#[path = "../support/tree.rs"]
mod tree;
use client::{Attr, Client, BADHANDLE, BAD_COOKIE, NOENT, ROFS, STALE};
use layerfs_nfs::protocol::xdr::Writer;
use std::{
    collections::BTreeSet,
    fs,
    net::TcpListener,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tree::{oracle, walk, Node};

const UID: u32 = 501;
const GID: u32 = 20;
const MANY: usize = 700;
const BIG: usize = 300_001;

fn temp(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("layerfs-nfs-{}-{label}", std::process::id()))
}
fn source(root: &Path) {
    fs::create_dir_all(root.join("src/nested/deep")).unwrap();
    fs::create_dir_all(root.join("many")).unwrap();
    fs::create_dir_all(root.join("emptydir")).unwrap();
    fs::write(root.join("README.md"), b"# fixture\nhello nfs\n").unwrap();
    fs::write(
        root.join("big.bin"),
        (0..BIG).map(|n| (n % 251) as u8).collect::<Vec<_>>(),
    )
    .unwrap();
    fs::write(root.join("empty"), b"").unwrap();
    fs::write(root.join("src/lib.rs"), b"pub fn answer() -> u32 { 42 }\n").unwrap();
    fs::write(root.join("src/nested/deep/file.txt"), b"deep\n").unwrap();
    fs::hard_link(root.join("src/lib.rs"), root.join("src/lib-alias.rs")).unwrap();
    std::os::unix::fs::symlink("src/lib.rs", root.join("link")).unwrap();
    std::os::unix::fs::symlink("../nowhere", root.join("dangling")).unwrap();
    fs::write(root.join("unicod\u{e9}.txt"), "caf\u{e9}\n").unwrap();
    fs::write(root.join("run.sh"), b"#!/bin/sh\necho run\n").unwrap();
    fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    for n in 0..MANY {
        fs::write(root.join(format!("many/f-{n:04}")), format!("{n}\n")).unwrap();
    }
}
#[test]
fn a_committed_branch_reads_completely_over_nfs() {
    let base = temp("complete");
    let tree = base.join("tree");
    source(&tree);
    let expected = oracle(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    assert_eq!(rig.entries as usize, expected.len());
    let server = rig.serve(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID);
    let mut client = Client::connect(server.local_addr(), UID, GID);

    let (paths, bytes, identities) = walk(&mut client, &expected, 4096, (UID, GID));
    assert_eq!(paths, expected.len());
    assert!(bytes > BIG);
    // One inode behind both names of the hard link, two names for it, and
    // distinct inodes everywhere else.
    let alias = expected.iter().find_map(|(path, node)| match node {
        Node::File { ino, .. } if path == Path::new("src/lib.rs") => Some(*ino),
        _ => None,
    });
    let fileids = &identities[&alias.unwrap()];
    assert_eq!(fileids.len(), 1, "both names show one fileid");
    let lib = client.mnt("/");
    let (src, _) = client.lookup(&lib, b"src").unwrap();
    let (_, lib_attr) = client.lookup(&src, b"lib.rs").unwrap();
    assert_eq!(lib_attr.nlink, 2);
    let all: BTreeSet<u64> = identities.values().flatten().copied().collect();
    assert_eq!(
        all.len(),
        identities.len(),
        "distinct inodes, distinct fileids"
    );

    // Re-walking takes no further engine references: one per handed-out serial.
    // Every path but the root holds one reference; the hard link's two names
    // share one serial.
    let serials = expected.len() - 2;
    let held = server.held();
    assert_eq!(held.lookups, serials, "one reference per non-root serial");
    walk(&mut client, &expected, 64 * 1024, (UID, GID));
    assert_eq!(server.held().lookups, held.lookups);

    let released = server.stop();
    assert_eq!(released.lookups, serials);
    assert_eq!(released.files, 0);
    assert!(released.directories > 0);
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0, "every Store reader was given back");
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn plain_readdir_only_refreshes_parents_of_known_directories() {
    const CHILDREN: usize = 80;
    let base = temp("readdir-parents");
    let tree = base.join("tree");
    for index in 0..CHILDREN {
        fs::create_dir_all(tree.join(format!("dir-{index:03}"))).unwrap();
    }
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, true);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (known, _) = client.lookup(&root, b"dir-000").unwrap();
    let parents = server.held().directory_parents;

    let (mut cookie, mut verifier, mut listed) = (0, 0, 0);
    let mut eof = false;
    for _ in 0..CHILDREN + 2 {
        let (entries, next, end) = client.readdir(&root, cookie, verifier, 512, false).unwrap();
        listed += entries.len();
        assert!(entries.iter().all(|entry| entry.handle.is_none()));
        if end {
            eof = true;
            break;
        }
        cookie = entries
            .last()
            .expect("every nonfinal reply advances")
            .cookie;
        verifier = next;
    }
    assert!(eof, "the directory was fully enumerated");
    assert_eq!(listed, CHILDREN + 2);
    assert_eq!(server.held().directory_parents, parents);
    assert_eq!(client.lookup(&known, b"..").unwrap().0, root);

    let (entries, _, eof) = client.readdir(&root, 0, 0, 4096, true).unwrap();
    assert!(!eof, "the plus budget must leave unissued handles");
    let newly_issued = entries
        .iter()
        .find(|entry| entry.name == b"dir-001")
        .and_then(|entry| entry.handle.as_ref())
        .expect("fresh READDIRPLUS issues a handle");
    let newly_issued_count = entries
        .iter()
        .filter(|entry| entry.handle.is_some() && entry.name != b"dir-000")
        .count();
    assert_eq!(
        server.held().directory_parents,
        parents + newly_issued_count
    );
    assert_eq!(client.lookup(newly_issued, b"..").unwrap().0, root);

    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn readdirplus_lists_a_directory_with_attributes_and_handles() {
    use std::os::unix::ffi::OsStrExt;
    let base = temp("plus");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, true);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (src, _) = client.lookup(&root, b"src").unwrap();
    let held = server.held().lookups;

    // One reply lists the whole directory: the window that lists its last
    // name is its end, so no further request is spent on an empty one.
    let calls = client.calls;
    let (entries, _, eof, directory) = client
        .readdir_with_directory(&src, 0, 0, 4096, true)
        .unwrap();
    assert_eq!(client.calls - calls, 1, "one READDIRPLUS for the directory");
    assert!(eof, "the reply that lists the last name is the end");
    // `src` is inherited from the committed base: the window reads no local
    // row of it, so the reply says nothing about the directory rather than
    // repeating the facts this export last observed for it.
    assert_eq!(
        directory, None,
        "no dir_attributes for an inherited directory"
    );
    let names: BTreeSet<Vec<u8>> = entries.iter().map(|entry| entry.name.clone()).collect();
    assert_eq!(
        names,
        [
            b".".to_vec(),
            b"..".to_vec(),
            b"lib.rs".to_vec(),
            b"lib-alias.rs".to_vec(),
            b"nested".to_vec()
        ]
        .into_iter()
        .collect::<BTreeSet<_>>()
    );
    let mut read = 0;
    for entry in &entries {
        // The dots name objects the client already holds; a real name says
        // what it is and hands out the handle to read it without a LOOKUP.
        if entry.name == b"." || entry.name == b".." {
            assert_eq!((&entry.attr, &entry.handle), (&None, &None), "dots");
            continue;
        }
        let attr = entry.attr.clone().expect("READDIRPLUS attributes");
        let handle = entry.handle.clone().expect("READDIRPLUS handle");
        assert_eq!(handle.len(), 25, "a full NFSv3 handle");
        assert_eq!(attr.fileid, entry.fileid, "the same identity");
        // The same facts a LOOKUP reports, and the handle answers alone.
        let (found, looked_up) = client.lookup(&src, &entry.name).unwrap();
        assert_eq!(found, handle, "LOOKUP hands out the same handle");
        assert_eq!(looked_up, attr, "LOOKUP reports the same attributes");
        assert_eq!(client.getattr(&handle).unwrap(), attr, "the handle answers");
        if attr.kind == 1 {
            let bytes = client.read_all(&handle, 128 * 1024);
            let expected = fs::read(
                tree.join("src")
                    .join(std::ffi::OsStr::from_bytes(&entry.name)),
            )
            .unwrap();
            assert_eq!(bytes, expected, "bytes from the listed handle");
            read += bytes.len();
        }
    }
    assert!(read > 0, "the listing's handles read the files");
    // READDIR still answers the same directory in one reply.
    let calls = client.calls;
    let (entries, _, eof) = client.readdir(&src, 0, 0, 4096, false).unwrap();
    assert_eq!(client.calls - calls, 1, "one READDIR for the directory");
    assert!(eof);
    assert_eq!(entries.len(), names.len(), "READDIR lists the same names");
    // Every serial that came with a handle holds exactly one reference, and
    // two names of one inode share it.
    let named: BTreeSet<u64> = entries
        .iter()
        .filter(|entry| entry.name != b"." && entry.name != b"..")
        .map(|entry| entry.fileid)
        .collect();
    assert_eq!(
        server.held().lookups,
        held + named.len(),
        "one reference per listed inode"
    );
    let serials = server.held().lookups;
    let released = server.stop();
    assert_eq!(released.lookups, serials, "every reference given back");
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0, "every Store reader was given back");
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn readdirplus_reports_a_local_directorys_own_rows() {
    let base = temp("local");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    // Names this export created live in the Workspace, not in its base: their
    // attributes come from the local inode row the listing already read.
    client.mkdir(&root, b"made", 0o755).unwrap();
    let (made, _) = client.lookup(&root, b"made").unwrap();
    let file = client.touch(&made, b"entry", 0o644).unwrap();
    client.write(&file.handle, 0, b"local row\n").unwrap();
    let (file_dot, file_attr) = client.lookup(&made, b"entry").unwrap();

    let (entries, _, eof, directory) = client
        .readdir_with_directory(&made, 0, 0, 4096, true)
        .unwrap();
    assert!(eof);
    let entry = entries
        .iter()
        .find(|entry| entry.name == b"entry")
        .expect("the created name");
    assert_eq!(entry.handle.clone(), Some(file_dot), "the same handle");
    assert_eq!(entry.attr.clone(), Some(file_attr), "the same attributes");
    let made_attr = client.getattr(&made).unwrap();
    assert_eq!(
        directory,
        Some(made_attr),
        "the created directory's own row"
    );
    // The reference the listing hands out is the one the name's removal
    // gives back, so it is a real engine reference and not a second one.
    let held = server.held().lookups;
    client.remove(&made, b"entry").unwrap();
    assert_eq!(
        server.held().lookups,
        held - 1,
        "the listed reference is given back"
    );
    let released = server.stop();
    assert_eq!(released.lookups, held - 1, "every reference given back");
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn readdirplus_reports_inode_edits_under_inherited_names() {
    let base = temp("plus-inherited-edits");
    let tree = base.join("tree");
    source(&tree);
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
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (src, _) = client.lookup(&root, b"src").unwrap();
    let (file, initial) = client.lookup(&src, b"lib.rs").unwrap();
    let suffix = b"appended
";
    assert_eq!(
        client.write(&file, initial.size, suffix).unwrap().0 as usize,
        suffix.len()
    );
    client
        .setattr(
            &file,
            client::Set {
                mode: Some(0o600),
                ..client::Set::default()
            },
            None,
        )
        .unwrap();
    let current = client.getattr(&file).unwrap();
    assert_eq!(current.size, initial.size + suffix.len() as u64);
    assert_eq!(current.mode, 0o600);

    for _ in 0..2 {
        let directory_visits = watch.directory_visits.load(Ordering::Acquire);
        let bases = watch.bases.load(Ordering::Acquire);
        let (entries, _, eof) = client.readdir(&src, 0, 0, 4096, true).unwrap();
        assert!(eof);
        assert_eq!(
            watch.directory_visits.load(Ordering::Acquire) - directory_visits,
            1
        );
        assert!(watch.bases.load(Ordering::Acquire) - bases <= 1);
        for name in [b"lib.rs".as_slice(), b"lib-alias.rs"] {
            let entry = entries.iter().find(|entry| entry.name == name).unwrap();
            assert_eq!(entry.attr.as_ref(), Some(&current));
            assert_eq!(entry.handle.as_ref(), Some(&file));
        }
    }
    // Force a cold owner visit without evicting the export's shared cache.
    // Its continuation should keep an unchanged binding through unrelated
    // publication and omit only a candidate whose actual name was replaced.
    let (_, descriptor, _) = client.readdir(&src, 0, 0, 4096, false).unwrap();
    let operation = rig.bound.operation().unwrap();
    let workspace = operation.workspace();
    let route = workspace.route();
    let resident = Arc::new(layerfs_vfs::CanonicalClient::resident(Arc::new(
        layerfs_vfs::CanonicalCache::new(0),
    )));
    let visit = workspace
        .kernel_directory_visit(
            resident,
            rig.mount,
            client::serial(&src),
            descriptor,
            layerfs_vfs::KernelDirectoryRead {
                offset: 2,
                after: None,
                attributes: true,
                names: layerfs_overlay::PAGE_ROWS,
            },
        )
        .unwrap();
    let visit = operation
        .overlay()
        .kernel_directory_visit(route, visit)
        .unwrap();
    assert!(
        visit.listing.is_none(),
        "the initial names must need a Store read"
    );
    let scope = visit.page.attribute_scope().unwrap();
    drop(visit);
    client.touch(&root, b"unrelated", 0o644).unwrap();
    let candidates = || {
        [b"lib.rs".as_slice(), b"lib-alias.rs"]
            .into_iter()
            .map(|name| layerfs_overlay::KernelDirectoryAttributeCandidate {
                name: name.to_vec(),
                serial: client::serial(&file),
                inherited_binding: true,
            })
            .collect()
    };
    let refreshed = operation
        .overlay()
        .kernel_directory_attributes(route, scope, candidates())
        .unwrap();
    assert!(refreshed.iter().all(|attr| matches!(attr, layerfs_overlay::KernelDirectoryAttribute::Local(row) if row.size == current.size && row.mode == current.mode as u16)));

    client.remove(&src, b"lib-alias.rs").unwrap();
    client.touch(&src, b"lib-alias.rs", 0o644).unwrap();
    let refreshed = operation
        .overlay()
        .kernel_directory_attributes(route, scope, candidates())
        .unwrap();
    assert!(
        matches!(&refreshed[..], [layerfs_overlay::KernelDirectoryAttribute::Local(row), layerfs_overlay::KernelDirectoryAttribute::Unverified] if row.nlink == 1)
    );
    drop(operation);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn an_inherited_directorys_listing_never_answers_a_stale_observation() {
    let base = temp("inherited");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let first = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut client = Client::connect(first.local_addr(), UID, GID);
    let root = client.mnt("/");
    // `many` comes from the committed base: the overlay holds no local row of
    // it, so no listing visit reads the directory's own row.
    let (many, _) = client.lookup(&root, b"many").unwrap();
    let before = client.getattr(&many).unwrap();
    assert_eq!(before.nlink, 1, "live directories report st_nlink == 1");

    // The first reply lists the two dots only, so the descriptor stays open
    // across the change below and the next reply continues this enumeration.
    // Its window read no row of `many`, so it carries no attributes of it
    // rather than the facts the OPENDIR visit observed.
    let (dots, verifier, eof, directory) = client
        .readdir_with_directory(&many, 0, 0, 300, true)
        .unwrap();
    assert!(!eof, "the enumeration continues after the dots");
    assert_eq!(
        directory, None,
        "an inherited directory's window reads no row to answer"
    );
    let cookie = dots.last().expect("the dots").cookie;

    // A second export of the same Workspace adds a child directory and updates
    // `many`'s mode, which this export does not observe: its last observation
    // of the directory is now older than the directory's own row, and nothing
    // ages it.
    let second = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut other = Client::connect(second.local_addr(), UID, GID);
    let other_root = other.mnt("/");
    let (target, _) = other.lookup(&other_root, b"many").unwrap();
    other.mkdir(&target, b"child", 0o755).unwrap();
    other
        .setattr(
            &target,
            client::Set {
                mode: Some(0o750),
                uid: None,
                gid: None,
                size: None,
                mtime: None,
            },
            None,
        )
        .unwrap();

    // The continued reply says the directory's current facts or nothing at
    // all; it never repeats the pre-change observation.
    let (_, _, _, directory) = client
        .readdir_with_directory(&many, cookie, verifier, 4096, true)
        .unwrap();
    let fresh = client.getattr(&many).unwrap();
    assert_eq!((fresh.mode, fresh.nlink), (0o750, 1));
    assert_ne!(
        directory,
        Some(before),
        "never the last observation of the directory"
    );
    assert!(
        directory.is_none() || directory == Some(fresh),
        "the current facts or no attributes at all: {directory:?}"
    );

    drop(client);
    drop(other);
    let released = first.stop();
    second.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_large_directory_keeps_its_names_and_its_references() {
    let base = temp("large");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, true);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (many, _) = client.lookup(&root, b"many").unwrap();
    let (entries, calls) = client.list(&many, 64 * 1024, true);
    assert!(calls > 1, "a budget spreads one directory over replies");
    let names: BTreeSet<Vec<u8>> = entries.iter().map(|entry| entry.name.clone()).collect();
    assert_eq!(names.len(), entries.len(), "no name twice");
    assert_eq!(names.len(), MANY + 2, "every name, once");
    let cookies: BTreeSet<u64> = entries.iter().map(|entry| entry.cookie).collect();
    assert_eq!(cookies.len(), entries.len(), "one cookie per name");
    // One reference per handed-out handle, none for a repeated reply.
    let held = server.held().lookups;
    assert_eq!(held, 1 + MANY, "the directory and one reference per entry");
    let (again, _) = client.list(&many, 64 * 1024, true);
    assert_eq!(again.len(), entries.len(), "the same names again");
    assert_eq!(
        server.held().lookups,
        held,
        "no second reference for a listed name"
    );
    let released = server.stop();
    assert_eq!(released.lookups, held, "every reference given back");
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_name_keeps_its_cookie_and_continues_whatever_the_verifier() {
    // A macOS client keeps one cookie verifier per directory, the last any
    // reply carried, and zeroes it when it drops its listing cache, while
    // each process resumes at the cookie of its own earlier reply. It also
    // caches listing blocks by their first cookie and finds a reader's
    // position by searching them for its cookie, so a block read again, by
    // a new enumeration or at the same cookie, must carry the same cookies.
    // Several rustc processes listing a `deps` folder cargo writes into
    // (parallel cargo on a host mount) met both: the export answered
    // NFS3ERR_STALE or NFS3ERR_BAD_COOKIE, or a re-read block carried new
    // cookies and the client skipped the rest of it, and rustc missed
    // crates (E0463).
    let base = temp("verifiers");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.serve(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (many, _) = client.lookup(&root, b"many").unwrap();
    let pairs = |entries: &[client::Entry]| -> Vec<(Vec<u8>, u64)> {
        entries
            .iter()
            .map(|entry| (entry.name.clone(), entry.cookie))
            .collect()
    };
    for plus in [false, true] {
        let (first, mine, eof) = client.readdir(&many, 0, 0, 1024, plus).unwrap();
        assert!(!eof, "plus={plus}");
        let (again, theirs, _) = client.readdir(&many, 0, 0, 1024, plus).unwrap();
        assert_ne!(mine, theirs, "two enumerations, two verifiers");
        assert_eq!(
            pairs(&again),
            pairs(&first),
            "a new enumeration, the same cookies"
        );
        let mut names: Vec<Vec<u8>> = first.iter().map(|entry| entry.name.clone()).collect();
        let mut cookie = first.last().unwrap().cookie;
        // Continue with the other enumeration's verifier, with 0 and with
        // its own, in turn; read each block twice, the second time at a
        // budget that ends it elsewhere.
        for step in 0.. {
            let sent = [theirs, 0, mine][step % 3];
            let (entries, _, eof) = client
                .readdir(&many, cookie, sent, 1024, plus)
                .unwrap_or_else(|status| panic!("cookie {cookie}, verifier {sent}: {status}"));
            let (shorter, _, _) = client.readdir(&many, cookie, sent, 600, plus).unwrap();
            assert!((!shorter.is_empty() && shorter.len() < entries.len()) || eof);
            assert_eq!(
                pairs(&shorter),
                pairs(&entries)[..shorter.len()],
                "the same block read again, the same cookies"
            );
            names.extend(entries.iter().map(|entry| entry.name.clone()));
            if eof {
                break;
            }
            cookie = entries.last().unwrap().cookie;
        }
        let unique: BTreeSet<&Vec<u8>> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "no duplicate (plus={plus})");
        assert_eq!(names.len(), MANY + 2, "every name (plus={plus})");
    }
    drop(client);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn cookies_refusals_and_stale_handles() {
    let base = temp("protocol");
    let tree = base.join("tree");
    source(&tree);
    let mut rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.serve(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (many, _) = client.lookup(&root, b"many").unwrap();

    // A small budget spreads one enumeration over many replies; every name
    // appears exactly once, in both procedures.
    for plus in [false, true] {
        let (entries, calls) = client.list(&many, 1024, plus);
        let names: BTreeSet<Vec<u8>> = entries.iter().map(|entry| entry.name.clone()).collect();
        assert_eq!(names.len(), entries.len(), "no duplicate (plus={plus})");
        assert_eq!(entries.len(), MANY + 2, "plus={plus}");
        assert!(calls > 10, "{calls} calls (plus={plus})");
    }
    // A cookie no enumeration published, whatever the verifier.
    for verifier in [0, 0xdead_beef] {
        assert_eq!(
            client.readdir(&many, u64::MAX, verifier, 4096, false),
            Err(BAD_COOKIE)
        );
    }
    // Missing names, a foreign handle and every changing procedure.
    assert_eq!(client.lookup(&root, b"absent").map(|_| ()), Err(NOENT));
    // Both LOOKUP answers carry the directory's attributes.
    let root_attr = client.getattr(&root).unwrap();
    let (status, found, directory) = client.lookup_with_directory(&root, b"many");
    assert_eq!(
        (status, found.map(|(handle, _)| handle)),
        (0, Some(many.clone()))
    );
    assert_eq!(directory, Some(root_attr.clone()));
    let (status, found, directory) = client.lookup_with_directory(&root, b"absent");
    assert_eq!((status, found), (NOENT, None));
    assert_eq!(directory, Some(root_attr));
    // Not a handle this export issues: wrong version or length. A version-1
    // handle of another engine mount is stale (its key is gone); a forged
    // tag under this mount is refused (see protocol.rs).
    assert_eq!(client.getattr(&[2; 25]), Err(BADHANDLE));
    assert_eq!(client.getattr(&[1; 10]), Err(BADHANDLE));
    assert_eq!(client.getattr(&[1; 25]), Err(STALE));
    for procedure in [2, 7, 8, 9, 10, 11, 12, 13, 14, 15, 21] {
        let mut arguments = Writer::new();
        arguments.opaque(&root);
        assert_eq!(client.nfs(procedure, &arguments).0, ROFS, "{procedure}");
    }
    // A read-only export grants reads only, whatever the mode allows.
    let (readme, readme_attr): (Vec<u8>, Attr) = client.lookup(&root, b"README.md").unwrap();
    let host = fs::metadata(tree.join("README.md")).unwrap().mode() & 0o7777;
    assert_eq!(readme_attr.mode, host);
    assert_eq!(host & 0o444, 0o444, "the fixture is readable by everyone");
    assert_eq!(client.access(&readme, 0x3f), Ok(0x01));
    let mut other = Client::connect(server.local_addr(), 1234, 1234);
    assert_eq!(other.access(&readme, 0x3f), Ok(0x01), "other: r--");
    let (run, _) = client.lookup(&root, b"run.sh").unwrap();
    assert_eq!(client.access(&run, 0x3f), Ok(0x01 | 0x20));
    // Reads beyond the end, and windows that are not page aligned.
    let (big, big_attr) = client.lookup(&root, b"big.bin").unwrap();
    assert_eq!(
        client.read(&big, big_attr.size + 10, 4096),
        Ok((vec![], true))
    );
    let (window, eof) = client.read(&big, 1000, 70_000).unwrap();
    assert!(!eof);
    assert_eq!(
        window,
        (1000..71_000).map(|n| (n % 251) as u8).collect::<Vec<_>>()
    );

    // A restarted export is a new engine mount: earlier handles are stale.
    drop(client);
    drop(other);
    let released = server.stop();
    rig.remount();
    let server = rig.serve(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    assert_eq!(client.getattr(&readme), Err(STALE));
    assert_eq!(client.getattr(&root), Err(STALE));
    let fresh = client.mnt("/");
    assert!(client.getattr(&fresh).is_ok());
    drop(client);
    let released_again = server.stop();
    assert!(released.lookups > 0);
    let (_, outstanding) = rig.stop(released_again);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_lookup_spends_one_owner_visit() {
    let base = temp("lookup");
    let tree = base.join("tree");
    source(&tree);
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
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");

    // RFC 1813 answers the entry's attributes and its directory's: the one
    // visit that resolved the name had to read the directory's row too. The
    // names are looked up once first, so the visit below is the steady state
    // and not the mount's first read of a base name.
    client.lookup(&root, b"src").unwrap();
    assert_eq!(client.lookup(&root, b"absent").map(|_| ()), Err(NOENT));
    let root_attr: Attr = client.getattr(&root).unwrap();

    let visits = watch.visits.load(Ordering::Acquire);
    let (status, found, directory) = client.lookup_with_directory(&root, b"src");
    assert_eq!(status, 0);
    let (_, src_attr) = found.clone().expect("the directory's own name");
    assert_eq!(
        watch.visits.load(Ordering::Acquire) - visits,
        1,
        "one owner visit for a LOOKUP and its directory"
    );
    assert_eq!(
        directory,
        Some(root_attr.clone()),
        "the directory it was named in"
    );

    // A missing name is one visit as well, and answers the directory facts
    // the export already published for it.
    let visits = watch.visits.load(Ordering::Acquire);
    let (status, found, directory) = client.lookup_with_directory(&root, b"absent");
    assert_eq!((status, found), (NOENT, None));
    assert_eq!(
        watch.visits.load(Ordering::Acquire) - visits,
        1,
        "one owner visit for a failing LOOKUP"
    );
    assert_eq!(directory, Some(root_attr));

    // The name resolved to the same inode a later LOOKUP reports, and the
    // directory half of the reply is the directory's own facts.
    let (_, again) = client.lookup(&root, b"src").unwrap();
    assert_eq!(again.fileid, src_attr.fileid, "the same inode");
    drop(client);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_listing_spends_one_owner_visit_and_reads_its_window_in_batches() {
    let base = temp("listing");
    let tree = base.join("tree");
    source(&tree);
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
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (many, _) = client.lookup(&root, b"many").unwrap();

    // A directory of 700 inherited names over several replies: one OPENDIR
    // visit for the whole enumeration, at most one Store reader per reply,
    // and never one per listed name — the window's names, kinds and facts
    // are read in batches outside the owner.
    let (visits, bases) = (
        watch.visits.load(Ordering::Acquire),
        watch.bases.load(Ordering::Acquire),
    );
    let directory_visits = watch.directory_visits.load(Ordering::Acquire);
    let cookie_publishes = watch.cookie_publishes.load(Ordering::Acquire);
    let (entries, calls) = client.list(&many, 64 * 1024, true);
    assert_eq!(
        watch.directory_visits.load(Ordering::Acquire) - directory_visits,
        calls
    );
    assert_eq!(
        watch.cookie_publishes.load(Ordering::Acquire) - cookie_publishes,
        calls
    );
    assert_eq!(
        watch.directory_attributes.load(Ordering::Acquire),
        0,
        "a clean inherited view needs no additional owner job"
    );
    assert!(calls > 1, "a budget spreads one directory over replies");
    assert_eq!(entries.len(), MANY + 2, "every name, once");
    for entry in entries
        .iter()
        .filter(|entry| entry.name != b"." && entry.name != b"..")
    {
        // Every inherited name arrives with both optional fields, so the
        // client needs no LOOKUP per name on a cold tree.
        assert!(
            entry.attr.is_some(),
            "READDIRPLUS attributes: {:?}",
            entry.name
        );
        assert!(
            entry.handle.is_some(),
            "READDIRPLUS handle: {:?}",
            entry.name
        );
    }
    assert_eq!(
        watch.visits.load(Ordering::Acquire) - visits,
        1,
        "one owner visit for the whole enumeration"
    );
    assert!(
        watch.bases.load(Ordering::Acquire) - bases <= calls,
        "at most one Store reader per reply, never one per name"
    );
    // Each handed-out handle holds one reference, and an identical reply
    // reuses the published offsets instead of taking more.
    let held = server.held().lookups;
    assert_eq!(held, 1 + MANY, "the directory and one reference per entry");
    let (again, _) = client.list(&many, 64 * 1024, true);
    assert_eq!(again.len(), entries.len(), "the same names again");
    assert_eq!(
        server.held().lookups,
        held,
        "no second reference for a listed name"
    );

    // A directory this export created is answered from the rows its visit
    // already read: its listing takes no Store reader at all.
    client.mkdir(&root, b"local", 0o755).unwrap();
    let (local, _) = client.lookup(&root, b"local").unwrap();
    client.touch(&local, b"a", 0o644).unwrap();
    let bases = watch.bases.load(Ordering::Acquire);
    let (entries, _, _) = client
        .readdir(&local, 0, 0, 4096, true)
        .map(|(entries, _, eof)| (entries, eof, ()))
        .unwrap();
    let created = entries
        .iter()
        .find(|entry| entry.name == b"a")
        .expect("the created name");
    assert!(
        created.attr.is_some() && created.handle.is_some(),
        "a local row carries its facts and its handle"
    );
    assert_eq!(
        watch.bases.load(Ordering::Acquire),
        bases,
        "a local listing takes no Store reader"
    );

    drop(client);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_companion_lookup_never_answers_a_stale_directory_observation() {
    let base = temp("lookup-companion-directory");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let first = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut client = Client::connect(first.local_addr(), UID, GID);
    let root = client.mnt("/");
    let made = client.mkdir(&root, b"watched", 0o755).unwrap();
    client.touch(&made.handle, b"file", 0o644).unwrap();
    let companion = client.touch(&made.handle, b"._file", 0o644).unwrap();
    let before = client.getattr(&made.handle).unwrap();
    assert_eq!((before.mode, before.nlink), (0o755, 1));

    // Another writer adds a child directory and updates mode; this export observes nothing.
    let second = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut other = Client::connect(second.local_addr(), UID, GID);
    let other_root = other.mnt("/");
    let (target, _) = other.lookup(&other_root, b"watched").unwrap();
    other.mkdir(&target, b"child", 0o755).unwrap();
    other
        .setattr(
            &target,
            client::Set {
                mode: Some(0o750),
                uid: None,
                gid: None,
                size: None,
                mtime: None,
            },
            None,
        )
        .unwrap();

    // The export answers a companion alone: no job read the directory, so the
    // reply carries no directory attributes rather than the last observation.
    let (status, found, directory) = client.lookup_with_directory(&made.handle, b"._file");
    assert_eq!(status, 0);
    assert_eq!(found.map(|(handle, _)| handle), Some(companion.handle));
    assert_eq!(directory, None, "never the last observation");

    // A failed LOOKUP read the directory's row: the export keeps those facts,
    // so a companion change's `wcc_data` answers them, not the older ones.
    let (status, _, directory) = client.lookup_with_directory(&made.handle, b"absent");
    assert_eq!(status, NOENT);
    let fresh = directory.expect("the failed LOOKUP's directory row");
    assert_eq!((fresh.mode, fresh.nlink), (0o750, 1));
    let removed = client.remove(&made.handle, b"._file").unwrap();
    assert_eq!(
        removed.after,
        Some(fresh),
        "the facts the failed LOOKUP read"
    );

    drop(client);
    drop(other);
    let released = first.stop();
    second.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_failed_lookup_answers_fresh_directory_facts_never_a_stale_observation() {
    let base = temp("lookup-directory");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let first = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut client = Client::connect(first.local_addr(), UID, GID);
    let root = client.mnt("/");
    let made = client.mkdir(&root, b"watched", 0o755).unwrap();
    let before = client.getattr(&made.handle).unwrap();
    assert_eq!((before.mode, before.nlink), (0o755, 1));

    // A second engine mount of the same Workspace adds a name and updates the
    // mode of the directory this export watches. This export observes no
    // publication for it, which is the install and other-writer case: its last
    // observation of the directory is now older than the directory's own row.
    let second = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut other = Client::connect(second.local_addr(), UID, GID);
    let other_root = other.mnt("/");
    let (target, _) = other.lookup(&other_root, b"watched").unwrap();
    other.mkdir(&target, b"child", 0o755).unwrap();
    other
        .setattr(
            &target,
            client::Set {
                mode: Some(0o750),
                uid: None,
                gid: None,
                size: None,
                mtime: None,
            },
            None,
        )
        .unwrap();

    // The failed LOOKUP answers the directory's current facts: the job that
    // found no name read the directory's row in the same visit. Nothing may
    // answer the last observation instead, which no time bound ages.
    let (status, found, directory) = client.lookup_with_directory(&made.handle, b"absent");
    assert_eq!((status, found), (NOENT, None));
    let fresh = client.getattr(&made.handle).unwrap();
    assert_eq!((fresh.mode, fresh.nlink), (0o750, 1));
    assert_eq!(directory, Some(fresh.clone()), "the current facts");
    assert_ne!(directory, Some(before), "never the last observation");

    // A name this export decides without an owner job reads no directory row
    // and answers no directory attributes, so a client falls back to its own
    // `actimeo` rather than restarting it on facts nothing refreshes.
    let (status, found, directory) = client.lookup_with_directory(&made.handle, b".");
    assert_eq!(status, 0);
    assert!(found.is_some());
    assert_eq!(directory, None, "no attributes for `.`");
    let (status, found, directory) = client.lookup_with_directory(&made.handle, b"..");
    assert_eq!(status, 0);
    assert!(found.is_some());
    assert_eq!(directory, None, "no attributes for `..`");

    // A silly name is kept by this export alone; its reply names none either.
    let open = client.touch(&made.handle, b"open", 0o644).unwrap();
    client
        .rename(
            &made.handle,
            b"open",
            &made.handle,
            b".nfs00000000000012ab00000001",
        )
        .unwrap();
    let (status, found, directory) =
        client.lookup_with_directory(&made.handle, b".nfs00000000000012ab00000001");
    assert_eq!(status, 0);
    assert_eq!(found.map(|(handle, _)| handle), Some(open.handle));
    assert_eq!(directory, None, "no attributes for a silly name");

    drop(client);
    drop(other);
    let released = first.stop();
    second.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}
