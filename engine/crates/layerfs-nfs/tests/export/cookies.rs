//! READDIR cookies stand for listed names: the same cookie for a name in
//! every enumeration, after an install and after the export forgot it, and a
//! cookie always resumes after its name, whatever descriptor published it
//! and whatever verifier comes with it. The macOS client depends on both:
//! it pairs cookies with whatever verifier it last saw, and finds a
//! reader's position by searching its cached blocks for the reader's cookie.
use crate::client;
use crate::rig;
use crate::spy;
use client::{Client, Entry, BAD_COOKIE};
use layerfs_nfs::kernel::{Kernel, DIRECTORIES_HELD};
use std::{
    collections::BTreeMap,
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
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
    rest_with(client, directory, cookie, verifier, false)
}

/// The same with READDIRPLUS when `plus`: every entry then carries its
/// attributes and its handle, since each reply publishes its own offsets.
fn rest_with(
    client: &mut Client,
    directory: &[u8],
    cookie: u64,
    verifier: u64,
    plus: bool,
) -> Vec<Entry> {
    let (mut cookie, mut verifier) = (cookie, verifier);
    let mut all = Vec::new();
    loop {
        let (entries, next, eof) = client
            .readdir(
                directory,
                cookie,
                verifier,
                if plus { 4096 } else { 1024 },
                plus,
            )
            .unwrap_or_else(|status| panic!("cookie {cookie}, verifier {verifier}: {status}"));
        verifier = next;
        if let Some(last) = entries.last() {
            cookie = last.cookie;
        }
        if plus {
            for entry in &entries {
                assert!(
                    entry.attr.is_some() && entry.handle.is_some(),
                    "{entry:?} carries its facts and handle"
                );
            }
        }
        all.extend(entries);
        if eof {
            return all;
        }
    }
}

/// Evicts every descriptor that published a name of another directory:
/// more enumerations of `other` than the export keeps open.
fn evict(client: &mut Client, other: &[u8]) {
    for _ in 0..=DIRECTORIES_HELD {
        first(client, other);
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
fn a_removed_name_resumes_after_its_publisher_was_closed() {
    let base = temp("removed-closed");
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
    let (e, _) = client.lookup(&root, b"e").unwrap();
    let (listed, _) = first(&mut client, &d);
    let last = listed.last().unwrap();
    // The cookie's name goes, then its publisher: the continuation starts a
    // fresh descriptor after a name the directory no longer has.
    client.remove(&d, last.name.as_slice()).unwrap();
    evict(&mut client, &e);
    let all = cookies(&mut client, &d);
    assert!(!all.contains_key(&name(last)));
    evict(&mut client, &e);
    assert_rest(&rest(&mut client, &d, last.cookie, 0), &all, &name(last));
    evict(&mut client, &e);
    assert_rest(
        &rest_with(&mut client, &d, last.cookie, 0, true),
        &all,
        &name(last),
    );
    drop(client);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_pruned_cookie_of_a_removed_name_still_resumes() {
    let base = temp("pruned-removed");
    source(&base.join("tree"));
    let mut rig = rig::Rig::new(
        &base.join("tree"),
        &base.join("rig"),
        Duration::from_secs(60),
    );
    rig.cookies_held = 4;
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (d, _) = client.lookup(&root, b"d").unwrap();
    let (e, _) = client.lookup(&root, b"e").unwrap();
    let (g, _) = client.lookup(&root, b"g").unwrap();
    let (listed, _) = first(&mut client, &d);
    let last = listed.last().unwrap();
    // The publisher closes and the table prunes `d`'s names; only then is
    // the cookie's name removed, so no listing can find it again.
    evict(&mut client, &e);
    cookies(&mut client, &g);
    client.remove(&d, last.name.as_slice()).unwrap();
    let resumed = rest(&mut client, &d, last.cookie, 0);
    let all = cookies(&mut client, &d);
    assert!(!all.contains_key(&name(last)));
    assert_rest(&resumed, &all, &name(last));
    drop(client);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_forgotten_cookie_resumes_a_readdirplus_listing() {
    let base = temp("pruned-plus");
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
    evict(&mut client, &e);
    cookies(&mut client, &g);
    let resumed = rest_with(&mut client, &d, last.cookie, 0, true);
    assert_rest(&resumed, &cookies(&mut client, &d), &name(last));
    drop(client);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn pruning_keeps_the_names_an_open_descriptor_published() {
    let base = temp("pruned-open");
    source(&base.join("tree"));
    let mut rig = rig::Rig::new(
        &base.join("tree"),
        &base.join("rig"),
        Duration::from_secs(60),
    );
    rig.cookies_held = 4;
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
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (d, _) = client.lookup(&root, b"d").unwrap();
    let (e, _) = client.lookup(&root, b"e").unwrap();
    let (g, _) = client.lookup(&root, b"g").unwrap();
    let (listed, _) = first(&mut client, &d);
    let last = listed.last().unwrap();
    // Two more directories' names double the table past its last pruning
    // while the publisher of `d`'s first reply stays open.
    cookies(&mut client, &e);
    cookies(&mut client, &g);
    let before = watch.directory_visits.load(Ordering::Relaxed);
    let (entries, _, _) = client.readdir(&d, last.cookie, 0, 1024, false).unwrap();
    assert_eq!(
        watch.directory_visits.load(Ordering::Relaxed) - before,
        1,
        "one visit on the open publisher, no listing to find the name"
    );
    let all = cookies(&mut client, &d);
    let want: Vec<(String, u64)> = all
        .iter()
        .filter(|(listed, _)| listed.as_str() > name(last).as_str())
        .take(entries.len())
        .map(|(listed, cookie)| (listed.clone(), *cookie))
        .collect();
    let got: Vec<(String, u64)> = entries.iter().map(|e| (name(e), e.cookie)).collect();
    assert_eq!(got, want);
    drop(client);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn unknown_cookies_are_refused_without_repeated_listings() {
    let base = temp("refused");
    source(&base.join("tree"));
    let rig = rig::Rig::new(
        &base.join("tree"),
        &base.join("rig"),
        Duration::from_secs(60),
    );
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
    let (e, _) = client.lookup(&root, b"e").unwrap();
    let all = cookies(&mut client, &e);
    let visits = || watch.directory_visits.load(Ordering::Relaxed);
    // Above the cookie range: never issued, refused without a visit.
    let before = visits();
    for cookie in [1 << 62, u64::MAX] {
        assert_eq!(
            client.readdir(&e, cookie, 0, 1024, false).map(|_| ()),
            Err(BAD_COOKIE)
        );
    }
    assert_eq!(visits(), before);
    // In range but no name's: one window lists all five names and ends the
    // directory, so the search stops there; asked again, no listing.
    let unissued = (3..).find(|c| !all.values().any(|v| v == c)).unwrap();
    assert_eq!(
        client.readdir(&e, unissued, 0, 1024, false).map(|_| ()),
        Err(BAD_COOKIE)
    );
    assert_eq!(visits() - before, 1, "one window, then the directory's end");
    assert_eq!(
        client
            .readdir(&e, unissued, 0xdead_beef, 1024, false)
            .map(|_| ()),
        Err(BAD_COOKIE)
    );
    assert_eq!(visits() - before, 1, "a refused cookie lists nothing again");
    drop(client);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

/// Every name of every directory hashes to one value, the largest cookie:
/// each further name probes past all earlier ones and wraps around to 3.
fn colliding(_: u64, _: &[u8]) -> u64 {
    u64::MAX
}

#[test]
fn colliding_names_keep_distinct_cookies_through_pruning() {
    let base = temp("colliding");
    source(&base.join("tree"));
    let mut rig = rig::Rig::new(
        &base.join("tree"),
        &base.join("rig"),
        Duration::from_secs(60),
    );
    rig.cookies_held = 4;
    rig.cookie_hash = Some(colliding);
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (d, _) = client.lookup(&root, b"d").unwrap();
    let (e, _) = client.lookup(&root, b"e").unwrap();
    let (g, _) = client.lookup(&root, b"g").unwrap();
    let all = cookies(&mut client, &d);
    let mut values: Vec<u64> = all.values().copied().collect();
    values.sort_unstable();
    values.dedup();
    assert_eq!(values.len(), NAMES, "every name has its own cookie");
    assert_eq!(all["f-000"], (1 << 62) - 1, "the first name keeps the hash");
    assert_eq!(all["f-001"], 3, "the next one wraps around past it");
    // Every publisher closes and the table prunes: probed names are pinned,
    // so each keeps its cookie and a continuation still finds its name.
    let (listed, _) = first(&mut client, &d);
    let last = listed.last().unwrap();
    evict(&mut client, &e);
    cookies(&mut client, &g);
    // A name that sorts first is numbered first by the next listing: it
    // probes past every kept name instead of taking the first one's value.
    client.touch(&d, b"a-new", 0o644).unwrap();
    let mut grown = all.clone();
    grown.insert("a-new".into(), NAMES as u64 + 2);
    assert_eq!(
        cookies(&mut client, &d),
        grown,
        "the same cookies after pruning"
    );
    evict(&mut client, &e);
    assert_rest(&rest(&mut client, &d, last.cookie, 0), &grown, &name(last));
    drop(client);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_claimed_descriptor_is_never_evicted() {
    let base = temp("claimed");
    source(&base.join("tree"));
    let rig = rig::Rig::new(
        &base.join("tree"),
        &base.join("rig"),
        Duration::from_secs(60),
    );
    let kernel = Kernel::new(
        Arc::new(layerfs_daemon::Mounted(rig.bound.clone())),
        rig.mount,
        UID,
        GID,
    );
    let root = kernel.root();
    let claimed = kernel.open_directory(root).unwrap();
    let handle = claimed.handle();
    // Enough opens to evict every unclaimed descriptor, the oldest first.
    for _ in 0..=DIRECTORIES_HELD {
        drop(kernel.open_directory(root).unwrap());
    }
    assert!(
        kernel.directory(root, handle).is_some(),
        "the claimed descriptor stays open"
    );
    drop(claimed);
    for _ in 0..=DIRECTORIES_HELD {
        drop(kernel.open_directory(root).unwrap());
    }
    assert!(
        kernel.directory(root, handle).is_none(),
        "given back, it is evicted like any other"
    );
    let (_, outstanding) = rig.stop(kernel.release());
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
