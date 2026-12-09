//! READDIR cookies stand for listed names: the same cookie for a name in
//! every enumeration, after an install and after the export forgot it, and a
//! cookie always resumes after its name, whatever descriptor published it
//! and whatever verifier comes with it. The macOS client depends on both:
//! it pairs cookies with whatever verifier it last saw, and finds a
//! reader's position by searching its cached blocks for the reader's cookie.
use crate::client;
use crate::rig;
use client::{Client, Entry, BAD_COOKIE};
use layerfs_nfs::kernel::DIRECTORIES_HELD;
use std::{
    collections::BTreeMap,
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    time::Duration,
};

const UID: u32 = 501;
const GID: u32 = 20;
const NAMES: usize = 300;

fn temp(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("layerfs-nfs-c{}-{label}", std::process::id()))
}

/// `d` with `NAMES` files, `e` with 5 and `g` with 30.
fn source(root: &Path) {
    drop(fs::remove_dir_all(root));
    for (directory, count) in [("d", NAMES), ("e", 5), ("g", 30)] {
        fs::create_dir_all(root.join(directory)).unwrap();
        for n in 0..count {
            fs::write(root.join(directory).join(format!("f-{n:03}")), b"x").unwrap();
        }
    }
}

fn name(entry: &Entry) -> String {
    String::from_utf8(entry.name.clone()).unwrap()
}

/// Every name of a whole listing with its cookie, dots left out.
fn cookies(client: &mut Client, directory: &[u8]) -> BTreeMap<String, u64> {
    let (entries, _) = client.list(directory, 64 * 1024, false);
    let names: Vec<String> = entries
        .iter()
        .map(name)
        .filter(|n| !n.starts_with('.'))
        .collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "names are listed in byte order");
    entries
        .iter()
        .filter(|entry| !name(entry).starts_with('.'))
        .map(|entry| (name(entry), entry.cookie))
        .collect()
}

/// The rest of a listing from `cookie` with `verifier`, in small replies.
fn rest(client: &mut Client, directory: &[u8], cookie: u64, verifier: u64) -> Vec<Entry> {
    let (mut cookie, mut verifier) = (cookie, verifier);
    let mut all = Vec::new();
    loop {
        let (entries, next, eof) = client
            .readdir(directory, cookie, verifier, 1024, false)
            .unwrap_or_else(|status| panic!("cookie {cookie}, verifier {verifier}: {status}"));
        verifier = next;
        if let Some(last) = entries.last() {
            cookie = last.cookie;
        }
        all.extend(entries);
        if eof {
            return all;
        }
    }
}

/// The first small reply of a fresh enumeration of `directory`.
fn first(client: &mut Client, directory: &[u8]) -> (Vec<Entry>, u64) {
    let (entries, verifier, _) = client.readdir(directory, 0, 0, 1024, false).unwrap();
    (entries, verifier)
}

/// Asserts `listed` holds every name of `expected` after `after`, once, each
/// with its cookie there.
fn assert_rest(listed: &[Entry], expected: &BTreeMap<String, u64>, after: &str) {
    let got: Vec<(String, u64)> = listed.iter().map(|e| (name(e), e.cookie)).collect();
    let want: Vec<(String, u64)> = expected
        .iter()
        .filter(|(name, _)| name.as_str() > after)
        .map(|(name, cookie)| (name.clone(), *cookie))
        .collect();
    assert_eq!(got, want);
}

#[test]
fn a_cookie_resumes_after_its_publisher_was_closed() {
    let base = temp("evicted");
    source(&base.join("tree"));
    let rig = rig::Rig::new(
        &base.join("tree"),
        &base.join("rig"),
        Duration::from_secs(60),
    );
    let server = rig.serve(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (d, _) = client.lookup(&root, b"d").unwrap();
    let (e, _) = client.lookup(&root, b"e").unwrap();
    let all = cookies(&mut client, &d);
    let (listed, verifier) = first(&mut client, &d);
    let last = listed.last().unwrap();
    // More enumerations than the export keeps open close every descriptor
    // that published `d`'s names.
    for _ in 0..=DIRECTORIES_HELD {
        first(&mut client, &e);
    }
    for sent in [verifier, 0, 0xdead_beef] {
        assert_rest(&rest(&mut client, &d, last.cookie, sent), &all, &name(last));
    }
    drop(client);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_forgotten_cookie_is_found_again_and_an_unissued_one_is_refused() {
    let base = temp("pruned");
    source(&base.join("tree"));
    let mut rig = rig::Rig::new(
        &base.join("tree"),
        &base.join("rig"),
        Duration::from_secs(60),
    );
    rig.cookies_held = 4;
    let server = rig.serve(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (d, _) = client.lookup(&root, b"d").unwrap();
    let (e, _) = client.lookup(&root, b"e").unwrap();
    let (g, _) = client.lookup(&root, b"g").unwrap();
    let (listed, _) = first(&mut client, &d);
    let last = listed.last().unwrap();
    // Close its publisher, then grow the table past its next pruning: `d`'s
    // names, published by no open descriptor, are forgotten.
    for _ in 0..=DIRECTORIES_HELD {
        first(&mut client, &e);
    }
    cookies(&mut client, &g);
    let resumed = rest(&mut client, &d, last.cookie, 0);
    let all = cookies(&mut client, &d);
    for entry in &listed {
        if !name(entry).starts_with('.') {
            assert_eq!(
                all[&name(entry)],
                entry.cookie,
                "forgetting renumbers nothing"
            );
        }
    }
    assert_rest(&resumed, &all, &name(last));
    // A cookie no name of `d` has.
    let unissued = (3..)
        .find(|cookie| !all.values().any(|c| c == cookie))
        .unwrap();
    assert_eq!(
        client.readdir(&d, unissued, 0, 1024, false).map(|_| ()),
        Err(BAD_COOKIE)
    );
    drop(client);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn an_install_keeps_every_cookie_and_resumes_a_listing() {
    let base = temp("installed");
    source(&base.join("tree"));
    let rig = rig::Rig::new(
        &base.join("tree"),
        &base.join("rig"),
        Duration::from_secs(60),
    );
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (d, _) = client.lookup(&root, b"d").unwrap();
    let before = cookies(&mut client, &d);
    let (listed, verifier) = first(&mut client, &d);
    let last = listed.last().unwrap();
    client.touch(&root, b"changed", 0o644).unwrap();
    assert!(rig.commit().history.is_some());
    server.installed().unwrap();
    assert_rest(
        &rest(&mut client, &d, last.cookie, verifier),
        &before,
        &name(last),
    );
    assert_eq!(
        cookies(&mut client, &d),
        before,
        "the same cookies after the install"
    );
    drop(client);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn removed_readded_and_renamed_names_keep_their_cookies() {
    let base = temp("changed");
    source(&base.join("tree"));
    let rig = rig::Rig::new(
        &base.join("tree"),
        &base.join("rig"),
        Duration::from_secs(60),
    );
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (d, _) = client.lookup(&root, b"d").unwrap();
    let before = cookies(&mut client, &d);
    let (listed, verifier) = first(&mut client, &d);
    let last = listed.last().unwrap();
    // During the listing: a listed name is removed and created again, a name
    // still ahead is removed, one ahead is renamed over another, and the name
    // the listing continues after is removed.
    client.remove(&d, b"f-001").unwrap();
    client.touch(&d, b"f-001", 0o644).unwrap();
    client.remove(&d, b"f-250").unwrap();
    client.rename(&d, b"f-260", &d, b"f-270").unwrap();
    client.remove(&d, last.name.as_slice()).unwrap();
    let after = cookies(&mut client, &d);
    let mut expected = before.clone();
    for gone in ["f-250", "f-260", name(last).as_str()] {
        expected.remove(gone);
    }
    assert_eq!(after, expected, "every remaining name keeps its cookie");
    for sent in [verifier, 0] {
        assert_rest(
            &rest(&mut client, &d, last.cookie, sent),
            &after,
            &name(last),
        );
    }
    drop(client);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn cookies_one_and_two_continue_after_the_dots_whatever_the_verifier() {
    let base = temp("dots");
    source(&base.join("tree"));
    let rig = rig::Rig::new(
        &base.join("tree"),
        &base.join("rig"),
        Duration::from_secs(60),
    );
    let server = rig.serve(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (d, _) = client.lookup(&root, b"d").unwrap();
    let all = cookies(&mut client, &d);
    // An unknown verifier, 0, and a descriptor opened to resume after a name.
    let (listed, _) = first(&mut client, &d);
    for _ in 0..=DIRECTORIES_HELD {
        first(&mut client, &root);
    }
    let (_, resumed, _) = client
        .readdir(&d, listed.last().unwrap().cookie, 0, 1024, false)
        .unwrap();
    for verifier in [0xdead_beef, 0, resumed] {
        assert_rest(&rest(&mut client, &d, 2, verifier), &all, "");
        let after_dot = rest(&mut client, &d, 1, verifier);
        assert_eq!(name(&after_dot[0]), "..");
        assert_rest(&after_dot[1..], &all, "");
    }
    drop(client);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}
