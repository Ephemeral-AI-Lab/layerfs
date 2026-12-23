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

/// The rigs below keep this many listed names before the first pruning, and
/// so prune at the removal of this many names with no listing between.
const HELD: usize = 4;

/// Removes the next `count` names of `d`, `f-NNN` from `*next` on.
fn remove_next(client: &mut Client, d: &[u8], next: &mut usize, count: usize) {
    for _ in 0..count {
        client
            .remove(d, format!("f-{:03}", *next).as_bytes())
            .unwrap();
        *next += 1;
    }
}

/// The cookie `name` takes in `e`, then forgotten by the export: `name` is
/// made, listed and removed, its publisher closed, and two prunings follow,
/// each at the `HELD`-th removal (the first counts `name`), with no listing.
/// The first keeps the removed name, the second forgets it, so a
/// continuation at the cookie lists `e` in search of it.
fn forgotten(client: &mut Client, dirs: [&[u8]; 3], name: &[u8], next: &mut usize) -> u64 {
    let [d, e, g] = dirs;
    // Enumerate `d` first so `d` has issued multi-page cookies and removals
    // from `d` count toward `cookies_removed` to trigger prunings.
    first(client, d);
    client.touch(e, name, 0o644).unwrap();
    let cookie = cookies(client, e)[std::str::from_utf8(name).unwrap()];
    client.remove(e, name).unwrap();
    evict(client, g);
    remove_next(client, d, next, 2 * HELD - 1);
    cookie
}

/// A writable export of a fresh rig keeping `HELD` names, over `services`
/// when given, with a client and the handles of `d`, `e` and `g`.
struct Held {
    base: PathBuf,
    rig: rig::Rig,
    server: layerfs_nfs::Server,
    client: Client,
    dirs: [Vec<u8>; 3],
}
impl Held {
    fn new(label: &str, watch: Option<Arc<spy::Watch>>) -> Self {
        let base = temp(label);
        source(&base.join("tree"));
        let mut rig = rig::Rig::new(
            &base.join("tree"),
            &base.join("rig"),
            Duration::from_secs(60),
        );
        rig.cookies_held = HELD;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = match watch {
            Some(watch) => {
                let services = Arc::new(spy::Spy {
                    inner: Arc::new(layerfs_daemon::Mounted(rig.bound.clone())),
                    watch,
                });
                rig.export_services(listener, services, UID, GID, false)
            }
            None => rig.export(listener, UID, GID, false),
        };
        let mut client = Client::connect(server.local_addr(), UID, GID);
        let root = client.mnt("/");
        let dirs = [b"d", b"e", b"g"].map(|name| client.lookup(&root, name).unwrap().0);
        Self {
            base,
            rig,
            server,
            client,
            dirs,
        }
    }
    fn dirs(&self) -> [Vec<u8>; 3] {
        self.dirs.clone()
    }
    fn stop(self) {
        drop(self.client);
        let (_, outstanding) = self.rig.stop(self.server.stop());
        assert_eq!(outstanding, 0);
        fs::remove_dir_all(self.base).unwrap();
    }
}

/// The first reply of `directory` ends at a name; its publisher closes and
/// the table prunes `directory`'s names; then `remove` takes that name. A
/// continuation at its cookie still resumes after it.
fn removed_after_pruning(label: &str, mkdirs: bool, remove: fn(&mut Client, &[u8], &[u8])) {
    let mut held = Held::new(label, None);
    let [_, e, g] = held.dirs();
    let client = &mut held.client;
    let root = client.mnt("/");
    let directory = if mkdirs {
        let k = client.mkdir(&root, b"k", 0o755).unwrap().handle;
        for n in 0..30 {
            client
                .mkdir(&k, format!("s-{n:03}").as_bytes(), 0o755)
                .unwrap();
        }
        k
    } else {
        client.lookup(&root, b"d").unwrap().0
    };
    let (listed, _) = first(client, &directory);
    let last = listed.last().unwrap();
    evict(client, &e);
    cookies(client, &g);
    remove(client, &directory, &last.name);
    let resumed = rest(client, &directory, last.cookie, 0);
    let all = cookies(client, &directory);
    assert!(!all.contains_key(&name(last)), "{label}");
    assert_rest(&resumed, &all, &name(last));
    held.stop();
}

#[test]
fn a_name_renamed_away_after_pruning_still_resumes() {
    removed_after_pruning("renamed-away", false, |client, d, name| {
        let root = client.mnt("/");
        let (e, _) = client.lookup(&root, b"e").unwrap();
        client.rename(d, name, &e, name).unwrap();
    });
}

#[test]
fn a_directory_removed_after_pruning_still_resumes() {
    removed_after_pruning("rmdir", true, |client, k, name| {
        client.rmdir(k, name).unwrap();
    });
}

#[test]
fn a_name_silly_renamed_after_pruning_still_resumes() {
    removed_after_pruning("silly", false, |client, d, name| {
        client.rename(d, name, d, b".nfs.0000abcd.0001").unwrap();
    });
}

#[test]
fn a_removed_name_outlives_one_pruning_forced_by_removals() {
    let mut held = Held::new("forced", None);
    let [d, e, g] = held.dirs();
    let client = &mut held.client;
    first(client, &d);
    first(client, &g);
    let all = cookies(client, &e);
    let mut next = 0;
    // The removal of `f-002` from `e` and `HELD - 1` more, no listing
    // between: the last of them prunes, and keeps the removed name.
    evict(client, &g);
    client.remove(&e, b"f-002").unwrap();
    remove_next(client, &d, &mut next, HELD - 1);
    let mut left = all.clone();
    left.remove("f-002");
    assert_rest(&rest(client, &e, all["f-002"], 0), &left, "f-002");
    // `HELD` more prune again: the removed name, from before the previous
    // pruning, is forgotten, so no listing finds its cookie.
    remove_next(client, &d, &mut next, HELD);
    assert_eq!(
        client.readdir(&e, all["f-002"], 0, 1024, false).map(|_| ()),
        Err(BAD_COOKIE)
    );
    held.stop();
}

#[test]
fn a_name_made_in_a_directory_lifts_its_refused_cookies() {
    let mut held = Held::new("lifted", None);
    let [d, e, g] = held.dirs();
    let client = &mut held.client;
    let mut next = 0;
    let (f, _) = client.lookup(&e, b"f-000").unwrap();
    // RENAME last: its source removal counts towards the next pruning.
    for made in ["create", "mkdir", "symlink", "link", "rename"] {
        let name = format!("zz-{made}");
        let cookie = forgotten(client, [&d, &e, &g], name.as_bytes(), &mut next);
        assert_eq!(
            client.readdir(&e, cookie, 0, 1024, false).map(|_| ()),
            Err(BAD_COOKIE),
            "{made}: no name has the cookie"
        );
        let name = name.as_bytes();
        match made {
            "create" => drop(client.touch(&e, name, 0o644).unwrap()),
            "mkdir" => drop(client.mkdir(&e, name, 0o755).unwrap()),
            "symlink" => drop(client.symlink(&e, name, b"f-000").unwrap()),
            "link" => drop(client.link(&f, &e, name).unwrap()),
            _ => drop(client.rename(&d, b"f-299", &e, name).unwrap()),
        }
        let resumed = rest(client, &e, cookie, 0);
        assert_rest(&resumed, &cookies(client, &e), &format!("zz-{made}"));
    }
    held.stop();
}

#[test]
fn a_search_that_missed_a_name_listed_meanwhile_refuses_nothing() {
    let watch = Arc::new(spy::Watch::default());
    let mut held = Held::new("raced", Some(watch.clone()));
    let [d, e, g] = held.dirs();
    let mut next = 0;
    let cookie = forgotten(&mut held.client, [&d, &e, &g], b"zz-new", &mut next);
    let (entered, entering) = std::sync::mpsc::channel();
    let (proceed, proceeding) = std::sync::mpsc::channel();
    *watch.pause_directory.lock().unwrap() = Some(spy::PauseMutation {
        entered,
        proceed: proceeding,
    });
    // The search's one window is read without the name; before it ends,
    // another client makes the name and lists it under that cookie.
    let mut client = std::mem::replace(
        &mut held.client,
        Client::connect(held.server.local_addr(), UID, GID),
    );
    let searching = {
        let e = e.clone();
        std::thread::spawn(move || {
            let found = client.readdir(&e, cookie, 0, 1024, false).map(|_| ());
            (client, found)
        })
    };
    entering.recv_timeout(Duration::from_secs(5)).unwrap();
    held.client.touch(&e, b"zz-new", 0o644).unwrap();
    assert_eq!(cookies(&mut held.client, &e)["zz-new"], cookie);
    proceed.send(()).unwrap();
    let (client, found) = searching.join().unwrap();
    assert_eq!(found, Err(BAD_COOKIE), "the window had no such name");
    drop(std::mem::replace(&mut held.client, client));
    // The name's publisher closes and a pruning forgets it: its cookie is
    // found again by a listing, not refused.
    evict(&mut held.client, &g);
    remove_next(&mut held.client, &d, &mut next, HELD);
    let resumed = rest(&mut held.client, &e, cookie, 0);
    assert_rest(&resumed, &cookies(&mut held.client, &e), "zz-new");
    held.stop();
}

#[test]
fn a_reply_that_names_a_refused_cookie_lifts_it() {
    let mut held = Held::new("reply-lifts", None);
    let [d, e, g] = held.dirs();
    let mut next = 0;
    let cookie = forgotten(&mut held.client, [&d, &e, &g], b"zz-new", &mut next);
    let client = &mut held.client;
    assert_eq!(
        client.readdir(&e, cookie, 0, 1024, false).map(|_| ()),
        Err(BAD_COOKIE)
    );
    // Another export of the same Workspace makes the name, so this export
    // learns of it only from its own listing.
    let other = held
        .rig
        .export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut maker = Client::connect(other.local_addr(), UID, GID);
    let root = maker.mnt("/");
    let (e_other, _) = maker.lookup(&root, b"e").unwrap();
    maker.touch(&e_other, b"zz-new", 0o644).unwrap();
    drop(maker);
    other.stop();
    assert_eq!(cookies(client, &e)["zz-new"], cookie);
    evict(client, &g);
    remove_next(client, &d, &mut next, HELD);
    let resumed = rest(client, &e, cookie, 0);
    assert_rest(&resumed, &cookies(client, &e), "zz-new");
    held.stop();
}

#[test]
fn the_directory_table_shrinks_back_once_claims_are_given_back() {
    let base = temp("shrinks");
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
    // Every descriptor claimed: one more open evicts none.
    let claims: Vec<_> = (0..=DIRECTORIES_HELD)
        .map(|_| kernel.open_directory(root).unwrap())
        .collect();
    let handles: Vec<u64> = claims.iter().map(|claim| claim.handle()).collect();
    drop(claims);
    // The next open closes the two oldest, back below the bound.
    drop(kernel.open_directory(root).unwrap());
    assert!(kernel.directory(root, handles[0]).is_none());
    assert!(kernel.directory(root, handles[1]).is_none());
    assert!(kernel.directory(root, handles[2]).is_some());
    let (_, outstanding) = rig.stop(kernel.release());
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

#[test]
fn batch_remove_without_active_enumeration_skips_dead_cookies_and_prunes() {
    let base = temp("batch-remove");
    drop(fs::remove_dir_all(&base));
    let tree = base.join("tree");
    fs::create_dir_all(tree.join("batch")).unwrap();
    fs::create_dir_all(tree.join("small")).unwrap();
    fs::create_dir_all(tree.join("other")).unwrap();
    for n in 0..10_000 {
        fs::write(tree.join(format!("batch/f-{n:05}")), b"").unwrap();
    }
    for n in 0..6 {
        fs::write(tree.join(format!("small/s-{n:02}")), b"").unwrap();
    }
    for n in 0..100 {
        fs::write(tree.join(format!("other/o-{n:03}")), b"").unwrap();
    }
    let mut rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(60));
    rig.cookies_held = 4;
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let (batch, _) = client.lookup(&root, b"batch").unwrap();
    let (small, _) = client.lookup(&root, b"small").unwrap();
    let (other, _) = client.lookup(&root, b"other").unwrap();

    // 10k REMOVEs on a never-enumerated directory insert zero cookie entries
    // and trigger zero prunings.
    for n in 0..10_000 {
        client
            .remove(&batch, format!("f-{n:05}").as_bytes())
            .unwrap();
    }
    let after_batch = server.held();
    assert_eq!(after_batch.cookies, 0);
    assert_eq!(after_batch.cookie_prunings, 0);

    // A single-page directory (`eof == true`) whose open handle is closed and
    // whose entries are pruned also skips re-inserting dead cookies on REMOVE.
    cookies(&mut client, &small);
    evict(&mut client, &other);
    cookies(&mut client, &other);
    let before_small = server.held();
    for n in 0..6 {
        client
            .remove(&small, format!("s-{n:02}").as_bytes())
            .unwrap();
    }
    let after_small = server.held();
    assert_eq!(after_small.cookies, before_small.cookies);
    assert_eq!(after_small.cookie_prunings, before_small.cookie_prunings);

    drop(client);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn concurrent_readdir_and_remove_preserves_remaining_entries() {
    let base = temp("concurrent-rm");
    drop(fs::remove_dir_all(&base));
    let tree = base.join("tree");
    fs::create_dir_all(tree.join("churn")).unwrap();
    fs::create_dir_all(tree.join("other")).unwrap();
    for n in 0..600 {
        fs::write(tree.join(format!("churn/f-{n:03}")), b"x").unwrap();
    }
    for n in 0..10 {
        fs::write(tree.join(format!("other/o-{n:02}")), b"x").unwrap();
    }
    let mut rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(60));
    rig.cookies_held = 32;
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let addr = server.local_addr();
    let mut reader = Client::connect(addr, UID, GID);
    let mut remover = Client::connect(addr, UID, GID);
    let root_r = reader.mnt("/");
    let (churn_r, _) = reader.lookup(&root_r, b"churn").unwrap();
    let (other_r, _) = reader.lookup(&root_r, b"other").unwrap();
    let root_w = remover.mnt("/");
    let (churn_w, _) = remover.lookup(&root_w, b"churn").unwrap();

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let remover_thread = std::thread::spawn(move || {
        for n in (0..600).step_by(2) {
            remover
                .remove(&churn_w, format!("f-{n:03}").as_bytes())
                .unwrap();
        }
        let _ = done_tx.send(());
        drop(remover);
    });

    let mut passes = 0usize;
    loop {
        let entries = rest_with(&mut reader, &churn_r, 2, 0, passes % 2 == 1);
        let names: Vec<String> = entries
            .iter()
            .map(name)
            .filter(|n| !n.starts_with('.'))
            .collect();
        let mut sorted = names.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(names, sorted, "concurrent listing must stay sorted/unique");
        for odd in (1..600).step_by(2) {
            let want = format!("f-{odd:03}");
            assert!(
                names.binary_search(&want).is_ok(),
                "unremoved entry {want} missing during concurrent remove"
            );
        }
        passes += 1;
        if passes % 3 == 0 {
            evict(&mut reader, &other_r);
        }
        if done_rx.try_recv().is_ok() && passes >= 2 {
            break;
        }
    }
    remover_thread.join().unwrap();
    let final_names: Vec<String> = rest(&mut reader, &churn_r, 0, 0)
        .into_iter()
        .map(|e| name(&e))
        .filter(|n| !n.starts_with('.'))
        .collect();
    let want: Vec<String> = (1..600).step_by(2).map(|n| format!("f-{n:03}")).collect();
    assert_eq!(final_names, want);

    drop(reader);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}
